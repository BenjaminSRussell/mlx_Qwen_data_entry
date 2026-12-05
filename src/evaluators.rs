//! Pure evaluator logic (port of `eval_harness/evaluators.py`): RAG metrics and the SLO check.
//! Fetching workload metrics from Postgres is not ported.

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};
use std::path::Path;

fn list<'a>(r: &'a Value, key: &str) -> &'a [Value] {
    r.get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn distinct(v: &[Value]) -> Vec<&Value> {
    let mut out: Vec<&Value> = Vec::new();
    for x in v {
        if !out.contains(&x) {
            out.push(x);
        }
    }
    out
}

fn avg(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    crate::aggregator::py_sum(v) / v.len() as f64
}

pub fn calculate_mrr(results: &[Value]) -> f64 {
    let rr: Vec<f64> = results
        .iter()
        .map(|r| {
            let relevant = list(r, "relevant");
            list(r, "retrieved")
                .iter()
                .position(|x| relevant.contains(x))
                .map_or(0.0, |i| 1.0 / (i + 1) as f64)
        })
        .collect();
    avg(&rr)
}

pub fn calculate_precision_at_k(results: &[Value], k: usize) -> f64 {
    let p: Vec<f64> = results
        .iter()
        .map(|r| {
            let got = &list(r, "retrieved")[..list(r, "retrieved").len().min(k)];
            if got.is_empty() {
                return 0.0;
            }
            let rel = list(r, "relevant");
            let hits = distinct(got)
                .into_iter()
                .filter(|x| rel.contains(x))
                .count();
            hits as f64 / got.len() as f64
        })
        .collect();
    avg(&p)
}

pub fn calculate_recall_at_k(results: &[Value], k: usize) -> f64 {
    let p: Vec<f64> = results
        .iter()
        .filter(|r| !list(r, "relevant").is_empty())
        .map(|r| {
            let got = &list(r, "retrieved")[..list(r, "retrieved").len().min(k)];
            let rel = distinct(list(r, "relevant"));
            let hits = rel.iter().filter(|x| got.contains(x)).count();
            hits as f64 / rel.len() as f64
        })
        .collect();
    avg(&p)
}

/// A missing dataset file yields an empty dataset (the Python logged a warning).
pub fn load_dataset(path: &Path) -> Result<Vec<Value>> {
    if !path.exists() {
        eprintln!("Dataset not found: {}", path.display());
        return Ok(vec![]);
    }
    match serde_json::from_str::<Value>(&std::fs::read_to_string(path)?)? {
        Value::Array(a) => Ok(a),
        _ => bail!("dataset must be a JSON array"),
    }
}

pub fn evaluate_rag(dataset: &[Value]) -> Value {
    if dataset.is_empty() {
        return json!({"error": "No dataset available", "mrr": 0.0, "precision_at_10": 0.0, "recall_at_10": 0.0});
    }
    json!({
        "mrr": calculate_mrr(dataset),
        "precision_at_10": calculate_precision_at_k(dataset, 10),
        "recall_at_10": calculate_recall_at_k(dataset, 10),
        "test_count": dataset.len(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SloMetrics {
    pub avg_p95_latency: f64,
    pub avg_p99_latency: f64,
    pub avg_error_rate: f64,
    pub total_queries: i64,
    pub total_errors: i64,
}

pub struct SloThresholds {
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub error_rate: f64,
}

impl Default for SloThresholds {
    fn default() -> Self {
        SloThresholds {
            p95_ms: 500.0,
            p99_ms: 1000.0,
            error_rate: 0.001,
        }
    }
}

pub fn evaluate_slo(m: Option<&SloMetrics>, t: &SloThresholds) -> Value {
    let Some(m) = m else {
        return json!({"error": "No workload data available", "slo_passed": false});
    };
    let mut violations = Map::new();
    for (name, actual, threshold) in [
        ("p95_latency", m.avg_p95_latency, t.p95_ms),
        ("p99_latency", m.avg_p99_latency, t.p99_ms),
        ("error_rate", m.avg_error_rate, t.error_rate),
    ] {
        if actual > threshold {
            violations.insert(
                name.into(),
                json!({"actual": actual, "threshold": threshold}),
            );
        }
    }
    json!({
        "slo_passed": violations.is_empty(),
        "violations": violations,
        "p95_latency_ms": m.avg_p95_latency,
        "p99_latency_ms": m.avg_p99_latency,
        "error_rate": m.avg_error_rate,
        "total_queries": m.total_queries,
        "total_errors": m.total_errors,
    })
}
