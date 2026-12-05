//! Workload aggregation (port of `profiler/aggregator.py`).

use crate::fingerprint::QueryFingerprinter;
use crate::models::{QueryLog, WorkloadSnapshot};
use crate::ts::Ts;
use std::collections::HashMap;

pub struct WorkloadAggregator {
    pub window_minutes: i64,
    pub min_query_count: usize,
    pub fingerprinter: QueryFingerprinter,
}

impl Default for WorkloadAggregator {
    fn default() -> Self {
        WorkloadAggregator {
            window_minutes: 60,
            min_query_count: 5,
            fingerprinter: QueryFingerprinter::default(),
        }
    }
}

/// CPython 3.12+ `sum()` of floats: Neumaier-compensated.
pub fn py_sum(values: &[f64]) -> f64 {
    let (mut sum, mut comp) = (0.0f64, 0.0f64);
    for &x in values {
        let t = sum + x;
        if !t.is_finite() {
            // overflow / inf / nan: fall back to plain addition for the rest, as CPython does
            return values.iter().fold(0.0, |a, b| a + b);
        }
        comp += if sum.abs() >= x.abs() {
            (sum - t) + x
        } else {
            (x - t) + sum
        };
        sum = t;
    }
    if comp != 0.0 && comp.is_finite() {
        sum + comp
    } else {
        sum
    }
}

/// (mantissa, exponent) with value = m * 2^e, for a finite normal or zero f64.
fn decompose(x: f64) -> Option<(i128, i32)> {
    if !x.is_finite() {
        return None;
    }
    if x == 0.0 {
        return Some((0, 0));
    }
    let bits = x.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i32;
    if exp == 0 {
        return None; // subnormal
    }
    let m = ((bits & ((1 << 52) - 1)) | (1 << 52)) as i128;
    Some((if x < 0.0 { -m } else { m }, exp - 1075))
}

/// `statistics.mean` for floats: the exact rational sum divided by n, correctly rounded once. Falls back to
/// a compensated sum when the values span too wide a range for exact 128-bit arithmetic.
pub fn mean(values: &[f64]) -> f64 {
    let n = values.len() as u128;
    let parts: Option<Vec<(i128, i32)>> = values.iter().map(|v| decompose(*v)).collect();
    let fallback = || py_sum(values) / values.len() as f64;
    let Some(parts) = parts else {
        return fallback();
    };
    let emin = parts
        .iter()
        .filter(|p| p.0 != 0)
        .map(|p| p.1)
        .min()
        .unwrap_or(0);
    let emax = parts
        .iter()
        .filter(|p| p.0 != 0)
        .map(|p| p.1)
        .max()
        .unwrap_or(0);
    if emax - emin > 40 || n >= 1 << 30 {
        return fallback();
    }
    let total: i128 = parts.iter().map(|(m, e)| m << (e - emin)).sum();
    if total == 0 {
        return 0.0;
    }
    let neg = total < 0;
    let mag = total.unsigned_abs();
    let sh = mag.leading_zeros();
    let num = mag << sh;
    let (q, r) = (num / n, num % n);
    let bits = 128 - q.leading_zeros();
    let drop = bits - 53;
    let mut mant = q >> drop;
    let rem = q & ((1u128 << drop) - 1);
    let half = 1u128 << (drop - 1);
    if rem > half || (rem == half && (r != 0 || mant & 1 == 1)) {
        mant += 1;
    }
    let exp = drop as i32 - sh as i32 + emin;
    let v = (mant as f64) * 2f64.powi(exp / 2) * 2f64.powi(exp - exp / 2);
    if neg {
        -v
    } else {
        v
    }
}

fn mean_i(values: &[i64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    // exact: sum as i128 then one division (matches statistics.mean on ints)
    let s: i128 = values.iter().map(|v| i128::from(*v)).sum();
    Some(s as f64 / values.len() as f64)
}

impl WorkloadAggregator {
    pub fn aggregate(
        &self,
        logs: &mut [QueryLog],
        snapshot_timestamp: Ts,
    ) -> Vec<WorkloadSnapshot> {
        if logs.is_empty() {
            return vec![];
        }
        let window_end = logs.iter().map(|l| l.timestamp).max().unwrap();
        let window_start = window_end.minus_minutes(self.window_minutes);
        let mut order: Vec<String> = Vec::new();
        let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, log) in logs.iter_mut().enumerate() {
            if !(window_start <= log.timestamp && log.timestamp <= window_end) {
                continue;
            }
            let fp = self.fingerprinter.fingerprint(&log.query);
            log.query_fingerprint = Some(fp.clone());
            if log.query_type.as_deref().is_none_or(str::is_empty) {
                log.query_type = Some(self.fingerprinter.extract_query_type(&log.query));
            }
            groups.entry(fp.clone()).or_insert_with(|| {
                order.push(fp.clone());
                Vec::new()
            });
            groups.get_mut(&fp).unwrap().push(i);
        }
        let mut snaps: Vec<WorkloadSnapshot> = order
            .iter()
            .filter(|fp| groups[*fp].len() >= self.min_query_count)
            .map(|fp| {
                create_snapshot(
                    fp,
                    &groups[fp].iter().map(|i| &logs[*i]).collect::<Vec<_>>(),
                    snapshot_timestamp,
                    window_start,
                    window_end,
                )
            })
            .collect();
        snaps.sort_by(|a, b| b.impact_score.total_cmp(&a.impact_score));
        snaps
    }
}

fn create_snapshot(fp: &str, logs: &[&QueryLog], ts: Ts, ws: Ts, we: Ts) -> WorkloadSnapshot {
    let times: Vec<f64> = logs.iter().map(|l| l.execution_time_ms).collect();
    let mut sorted = times.clone();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let at = |q: f64| sorted[((n as f64 * q) as usize).min(n - 1)];
    let vals = |f: fn(&QueryLog) -> Option<i64>| -> Vec<i64> {
        logs.iter().filter_map(|l| f(l)).collect()
    };
    let errors = logs.iter().filter(|l| !l.success).count();
    let total = py_sum(&times);
    let avg = mean(&times);
    let count = logs.len() as i64;
    WorkloadSnapshot {
        snapshot_timestamp: ts,
        window_start: ws,
        window_end: we,
        query_fingerprint: fp.to_string(),
        query_type: logs[0].query_type.clone(),
        query_source: logs[0].source.clone(),
        example_query: Some(logs[0].query.clone()),
        execution_count: count,
        total_execution_time_ms: total,
        avg_execution_time_ms: avg,
        p50_latency_ms: Some(at(0.50)),
        p95_latency_ms: Some(at(0.95)),
        p99_latency_ms: Some(at(0.99)),
        max_latency_ms: sorted.last().copied(),
        min_latency_ms: sorted.first().copied(),
        avg_rows_returned: mean_i(&vals(|l| l.rows_returned)),
        avg_rows_scanned: mean_i(&vals(|l| l.rows_scanned)),
        avg_buffer_hits: mean_i(&vals(|l| l.buffer_hits)),
        avg_buffer_misses: mean_i(&vals(|l| l.buffer_misses)),
        error_count: errors as i64,
        error_rate: errors as f64 / count as f64,
        impact_score: count as f64 * avg,
    }
}
