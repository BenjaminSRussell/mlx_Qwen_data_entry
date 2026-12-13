//! Live workload metrics from `pg_stat_statements` and their history (port of
//! `profiler/pg_stat_statements.py`). `pg_stat_statements` has no percentiles: p95/p99 are estimated as
//! `mean + z * stddev` (z = 1.645 / 2.326), capped at `max_exec_time`, and p50 uses the mean.

use crate::aggregator::py_sum;
use crate::db::{f, parse_ts, text, ts_param, Db};
use crate::fingerprint::QueryFingerprinter;
use crate::models::WorkloadSnapshot;
use crate::pyjson::float_repr;
use crate::ts::Ts;
use anyhow::{anyhow, bail, Result};
use std::collections::HashMap;
use std::path::Path;

pub const Z_P95: f64 = 1.645;
pub const Z_P99: f64 = 2.326;

pub const SETUP_HINT: &str = "pg_stat_statements is not available. Add it to shared_preload_libraries (e.g. `postgres -c \
shared_preload_libraries=pg_stat_statements`, then restart), run `CREATE EXTENSION pg_stat_statements;` in the target database, \
and give the profiler role `pg_read_all_stats` to see every user's statements. See README 'Live metrics from pg_stat_statements'.";

/// One `pg_stat_statements` row (cumulative since the last reset).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StatementRow {
    pub query: String,
    pub calls: i64,
    pub total_exec_time_ms: f64,
    pub mean_exec_time_ms: f64,
    pub stddev_exec_time_ms: f64,
    pub min_exec_time_ms: f64,
    pub max_exec_time_ms: f64,
    pub rows: i64,
    pub shared_blks_hit: i64,
    pub shared_blks_read: i64,
    pub queryid: Option<i64>,
    pub dbid: Option<i64>,
    pub userid: Option<i64>,
}

/// Identity across captures: (queryid, dbid, userid), or the query text if there is no queryid.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RowKey {
    Id(i64, Option<i64>, Option<i64>),
    Text(String, Option<i64>, Option<i64>),
}

impl StatementRow {
    pub fn key(&self) -> RowKey {
        match self.queryid {
            Some(q) => RowKey::Id(q, self.dbid, self.userid),
            None => RowKey::Text(self.query.clone(), self.dbid, self.userid),
        }
    }
}

const COLUMNS_13: &str = "s.queryid::int8, s.dbid::int8, s.userid::int8, s.query, s.calls::int8, s.total_exec_time::float8, \
    s.mean_exec_time::float8, s.stddev_exec_time::float8, s.min_exec_time::float8, s.max_exec_time::float8, s.rows::int8, \
    s.shared_blks_hit::int8, s.shared_blks_read::int8";
const COLUMNS_LEGACY: &str = "s.queryid::int8, s.dbid::int8, s.userid::int8, s.query, s.calls::int8, s.total_time::float8, \
    s.mean_time::float8, s.stddev_time::float8, s.min_time::float8, s.max_time::float8, s.rows::int8, \
    s.shared_blks_hit::int8, s.shared_blks_read::int8";

fn row_from(r: &tokio_postgres::Row) -> Result<StatementRow> {
    let i = |n| -> Result<i64> { Ok(r.try_get::<_, Option<i64>>(n)?.unwrap_or(0)) };
    let g = |n| -> Result<f64> { Ok(f(r, n)?.unwrap_or(0.0)) };
    Ok(StatementRow {
        queryid: r.try_get(0)?,
        dbid: r.try_get(1)?,
        userid: r.try_get(2)?,
        query: text(r, 3)?.unwrap_or_default(),
        calls: i(4)?,
        total_exec_time_ms: g(5)?,
        mean_exec_time_ms: g(6)?,
        stddev_exec_time_ms: g(7)?,
        min_exec_time_ms: g(8)?,
        max_exec_time_ms: g(9)?,
        rows: i(10)?,
        shared_blks_hit: i(11)?,
        shared_blks_read: i(12)?,
    })
}

pub struct PgStatStatementsSource<'a> {
    pub db: &'a Db,
    pub min_calls: i64,
    pub current_database_only: bool,
    pub limit: i64,
    pub include_utility: bool,
}

impl<'a> PgStatStatementsSource<'a> {
    pub fn new(db: &'a Db, min_calls: i64, current_database_only: bool) -> Self {
        PgStatStatementsSource {
            db,
            min_calls: min_calls.max(1),
            current_database_only,
            limit: 5000,
            include_utility: false,
        }
    }

    fn is_legacy(&self) -> Result<bool> {
        let rows = self
            .db
            .query(
                "SELECT column_name FROM information_schema.columns WHERE table_name = 'pg_stat_statements' \
                 AND column_name IN ('total_exec_time', 'total_time')",
                &[],
            )
            .map_err(|e| anyhow!("{SETUP_HINT} ({e})"))?;
        let cols: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
        if cols.is_empty() {
            bail!("{SETUP_HINT} (view pg_stat_statements not found)");
        }
        Ok(!cols.iter().any(|c| c == "total_exec_time"))
    }

    /// Current cumulative rows (calls >= `min_calls`), most expensive first.
    pub fn fetch(&self) -> Result<Vec<StatementRow>> {
        let cols = if self.is_legacy()? {
            COLUMNS_LEGACY
        } else {
            COLUMNS_13
        };
        let mut wher = vec![
            "s.calls >= $1".to_string(),
            "s.query IS NOT NULL".into(),
            "s.query <> '<insufficient privilege>'".into(),
        ];
        if self.current_database_only {
            wher.push(
                "s.dbid = (SELECT oid FROM pg_database WHERE datname = current_database())".into(),
            );
        }
        if !self.include_utility {
            // `\y` is the word boundary of PostgreSQL regexes; the Python used `\b`, which in PostgreSQL means a
            // backspace character, so its utility filter never matched anything.
            wher.push(
                "s.query !~* '^\\s*(BEGIN|COMMIT|ROLLBACK|SET|SHOW|RESET|DISCARD)\\y'".into(),
            );
            wher.push("s.query NOT ILIKE '%pg_stat_statements%'".into());
        }
        let sql = format!(
            "SELECT {cols} FROM pg_stat_statements s WHERE {} ORDER BY 7 DESC NULLS LAST LIMIT $2",
            wher.join(" AND ")
        );
        let rows = self
            .db
            .query(&sql, &[&self.min_calls, &self.limit])
            .map_err(|e| anyhow!("{SETUP_HINT} ({e})"))?;
        rows.iter().map(row_from).collect()
    }

    /// When the counters were last reset (PG 14+ `pg_stat_statements_info`), else `None`.
    pub fn stats_reset_at(&self) -> Option<Ts> {
        let rows = self
            .db
            .query(
                "SELECT stats_reset::timestamp::text FROM pg_stat_statements_info",
                &[],
            )
            .ok()?;
        let s: Option<String> = rows.first()?.try_get(0).ok()?;
        parse_ts(&s?).ok()
    }

    /// Reset the counters (needs superuser or EXECUTE on `pg_stat_statements_reset`).
    pub fn reset(&self) -> Result<()> {
        self.db.query("SELECT pg_stat_statements_reset()", &[])?;
        Ok(())
    }
}

/// Turn cumulative rows into per-window rows by subtracting the previous capture. A row whose counters went
/// backwards (view reset, or entry evicted and re-added) is taken as-is. Rows with no new calls are dropped.
pub fn delta_rows(
    current: &[StatementRow],
    previous: Option<&HashMap<RowKey, StatementRow>>,
) -> Vec<StatementRow> {
    let Some(previous) = previous.filter(|p| !p.is_empty()) else {
        return current.iter().filter(|r| r.calls > 0).cloned().collect();
    };
    let mut out = Vec::new();
    for r in current {
        let p = previous.get(&r.key());
        let Some(p) =
            p.filter(|p| r.calls >= p.calls && r.total_exec_time_ms >= p.total_exec_time_ms)
        else {
            if r.calls > 0 {
                out.push(r.clone());
            }
            continue;
        };
        let calls = r.calls - p.calls;
        if calls <= 0 {
            continue;
        }
        let total = r.total_exec_time_ms - p.total_exec_time_ms;
        let mean = total / calls as f64;
        let sq = |x: &StatementRow| {
            x.calls as f64 * (x.stddev_exec_time_ms.powi(2) + x.mean_exec_time_ms.powi(2))
        };
        let var = ((sq(r) - sq(p)) / calls as f64 - mean.powi(2)).max(0.0);
        out.push(StatementRow {
            query: r.query.clone(),
            calls,
            total_exec_time_ms: total,
            mean_exec_time_ms: mean,
            stddev_exec_time_ms: var.sqrt(),
            min_exec_time_ms: r.min_exec_time_ms,
            max_exec_time_ms: r.max_exec_time_ms,
            rows: (r.rows - p.rows).max(0),
            shared_blks_hit: (r.shared_blks_hit - p.shared_blks_hit).max(0),
            shared_blks_read: (r.shared_blks_read - p.shared_blks_read).max(0),
            queryid: r.queryid,
            dbid: r.dbid,
            userid: r.userid,
        });
    }
    out
}

/// Group rows by fingerprint (several queryids can normalise to one pattern) into snapshots.
pub fn rows_to_snapshots(
    rows: &[StatementRow],
    fp: &QueryFingerprinter,
    snapshot_ts: Ts,
    window_start: Ts,
    window_end: Ts,
    min_calls: i64,
) -> Vec<WorkloadSnapshot> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<&StatementRow>> = HashMap::new();
    for r in rows.iter().filter(|r| r.calls > 0) {
        let key = fp.fingerprint(&r.query);
        groups.entry(key.clone()).or_insert_with(|| {
            order.push(key.clone());
            Vec::new()
        });
        groups.get_mut(&key).unwrap().push(r);
    }
    let mut snaps = Vec::new();
    for key in &order {
        let rs = &groups[key];
        let calls: i64 = rs.iter().map(|r| r.calls).sum();
        if calls < min_calls.max(1) {
            continue;
        }
        let total = py_sum(&rs.iter().map(|r| r.total_exec_time_ms).collect::<Vec<_>>());
        let mean = total / calls as f64;
        let sum_sq = py_sum(
            &rs.iter()
                .map(|r| {
                    r.calls as f64 * (r.stddev_exec_time_ms.powi(2) + r.mean_exec_time_ms.powi(2))
                })
                .collect::<Vec<_>>(),
        );
        let sd = (sum_sq / calls as f64 - mean.powi(2)).max(0.0).sqrt();
        let mx = rs
            .iter()
            .map(|r| r.max_exec_time_ms)
            .fold(f64::NEG_INFINITY, f64::max);
        let mn = rs
            .iter()
            .map(|r| r.min_exec_time_ms)
            .fold(f64::INFINITY, f64::min);
        let cap = if mx > 0.0 { mx } else { f64::INFINITY };
        // max() keeps the first of equal elements
        let example = rs
            .iter()
            .fold(rs[0], |best, r| if r.calls > best.calls { r } else { best })
            .query
            .clone();
        let isum = |g: fn(&StatementRow) -> i64| {
            rs.iter().map(|r| g(r)).sum::<i64>() as f64 / calls as f64
        };
        let mut s = WorkloadSnapshot {
            snapshot_timestamp: snapshot_ts,
            window_start,
            window_end,
            query_fingerprint: key.clone(),
            query_type: Some(fp.extract_query_type(&example)),
            query_source: "postgres".into(),
            example_query: Some(example),
            execution_count: calls,
            total_execution_time_ms: total,
            avg_execution_time_ms: mean,
            p50_latency_ms: Some(mean.min(cap)),
            p95_latency_ms: Some((mean + Z_P95 * sd).min(cap)),
            p99_latency_ms: Some((mean + Z_P99 * sd).min(cap)),
            max_latency_ms: Some(mx),
            min_latency_ms: Some(mn),
            avg_rows_returned: Some(isum(|r| r.rows)),
            avg_rows_scanned: None,
            avg_buffer_hits: Some(isum(|r| r.shared_blks_hit)),
            avg_buffer_misses: Some(isum(|r| r.shared_blks_read)),
            error_count: 0,
            error_rate: 0.0,
            impact_score: 0.0,
        };
        s.impact_score = s.execution_count as f64 * s.avg_execution_time_ms;
        snaps.push(s);
    }
    snaps.sort_by(|a, b| b.impact_score.total_cmp(&a.impact_score));
    snaps
}

pub const STAT_COLUMNS: [&str; 16] = [
    "captured_at",
    "queryid",
    "dbid",
    "userid",
    "query_fingerprint",
    "query_type",
    "query",
    "calls",
    "total_exec_time_ms",
    "mean_exec_time_ms",
    "stddev_exec_time_ms",
    "min_exec_time_ms",
    "max_exec_time_ms",
    "rows",
    "shared_blks_hit",
    "shared_blks_read",
];

/// `qwen_dba.stat_snapshots`: every pg_stat_statements capture, for trends and deltas.
pub struct StatSnapshotStore<'a> {
    pub db: &'a Db,
    pub fingerprinter: QueryFingerprinter,
}

impl<'a> StatSnapshotStore<'a> {
    pub fn new(db: &'a Db) -> Self {
        StatSnapshotStore {
            db,
            fingerprinter: QueryFingerprinter::default(),
        }
    }

    pub fn save(&self, rows: &[StatementRow], captured_at: Ts) -> Result<usize> {
        let ts = ts_param(captured_at);
        self.db.with_tx(|db| {
            for r in rows {
                let fp = self.fingerprinter.fingerprint(&r.query);
                let qt = self.fingerprinter.extract_query_type(&r.query);
                db.execute(
                    "INSERT INTO qwen_dba.stat_snapshots (captured_at, queryid, dbid, userid, query_fingerprint, query_type, query, calls, \
                     total_exec_time_ms, mean_exec_time_ms, stddev_exec_time_ms, min_exec_time_ms, max_exec_time_ms, rows, shared_blks_hit, \
                     shared_blks_read) VALUES ($1::text::timestamp, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)",
                    &[&ts, &r.queryid, &r.dbid, &r.userid, &fp, &qt, &r.query, &r.calls, &r.total_exec_time_ms, &r.mean_exec_time_ms,
                      &r.stddev_exec_time_ms, &r.min_exec_time_ms, &r.max_exec_time_ms, &r.rows, &r.shared_blks_hit, &r.shared_blks_read],
                )?;
            }
            Ok(rows.len())
        })
    }

    /// (captured_at, statements, total calls), newest first.
    pub fn captures(&self, limit: i64) -> Result<Vec<(Ts, i64, i64)>> {
        let rows = self.db.query(
            "SELECT captured_at::text, COUNT(*)::int8, COALESCE(SUM(calls), 0)::int8 FROM qwen_dba.stat_snapshots GROUP BY captured_at \
             ORDER BY captured_at DESC LIMIT $1",
            &[&limit],
        )?;
        rows.iter()
            .map(|r| Ok((parse_ts(&r.get::<_, String>(0))?, r.get(1), r.get(2))))
            .collect()
    }

    pub fn latest_capture(&self, before: Option<Ts>) -> Result<Option<Ts>> {
        let rows = match before {
            Some(b) => {
                let b = ts_param(b);
                self.db.query("SELECT MAX(captured_at)::text FROM qwen_dba.stat_snapshots WHERE captured_at < $1::text::timestamp", &[&b])?
            }
            None => self.db.query(
                "SELECT MAX(captured_at)::text FROM qwen_dba.stat_snapshots",
                &[],
            )?,
        };
        match rows.first().and_then(|r| r.get::<_, Option<String>>(0)) {
            Some(s) => Ok(Some(parse_ts(&s)?)),
            None => Ok(None),
        }
    }

    pub fn load_capture(&self, captured_at: Ts) -> Result<HashMap<RowKey, StatementRow>> {
        let ts = ts_param(captured_at);
        let rows = self.db.query(
            "SELECT queryid, dbid, userid, query, calls, total_exec_time_ms, mean_exec_time_ms, stddev_exec_time_ms, min_exec_time_ms, \
             max_exec_time_ms, rows, shared_blks_hit, shared_blks_read FROM qwen_dba.stat_snapshots WHERE captured_at = $1::text::timestamp",
            &[&ts],
        )?;
        let mut out = HashMap::new();
        for r in &rows {
            let row = row_from(r)?;
            out.insert(row.key(), row);
        }
        Ok(out)
    }

    /// Delete captures older than `retention_days` (or before `before`). Returns rows deleted.
    pub fn prune(
        &self,
        retention_days: Option<f64>,
        before: Option<Ts>,
        now: Option<Ts>,
    ) -> Result<i64> {
        let before = match before {
            Some(b) => b,
            None => match retention_days.filter(|d| *d > 0.0) {
                Some(d) => Ts((now.unwrap_or_else(Ts::now)).0 - (d * 86_400.0 * 1e6) as i64),
                None => return Ok(0),
            },
        };
        let b = ts_param(before);
        let rows = self.db.query(
            "WITH d AS (DELETE FROM qwen_dba.stat_snapshots WHERE captured_at < $1::text::timestamp RETURNING 1) SELECT COUNT(*)::int8 FROM d",
            &[&b],
        )?;
        Ok(rows.first().map_or(0, |r| r.get(0)))
    }

    /// Write captures (oldest first) to CSV with a header row. Returns data rows written.
    pub fn export_csv(&self, path: &Path, since: Option<Ts>, until: Option<Ts>) -> Result<usize> {
        let mut wher: Vec<String> = vec![];
        let (s, u) = (since.map(ts_param), until.map(ts_param));
        let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![];
        if let Some(s) = &s {
            params.push(s);
            wher.push(format!("captured_at >= ${}::text::timestamp", params.len()));
        }
        if let Some(u) = &u {
            params.push(u);
            wher.push(format!("captured_at <= ${}::text::timestamp", params.len()));
        }
        let mut sql = "SELECT captured_at::text, queryid, dbid, userid, query_fingerprint, query_type, query, calls, total_exec_time_ms, \
                       mean_exec_time_ms, stddev_exec_time_ms, min_exec_time_ms, max_exec_time_ms, rows, shared_blks_hit, shared_blks_read \
                       FROM qwen_dba.stat_snapshots".to_string();
        if !wher.is_empty() {
            sql += &format!(" WHERE {}", wher.join(" AND "));
        }
        sql += " ORDER BY captured_at, queryid NULLS LAST, query_fingerprint";
        let rows = self.db.query(&sql, &params)?;
        let mut out = String::new();
        out += &csv_line(
            &STAT_COLUMNS
                .iter()
                .map(|c| (*c).to_string())
                .collect::<Vec<_>>(),
        );
        for r in &rows {
            let i = |n| {
                r.get::<_, Option<i64>>(n)
                    .map_or(String::new(), |v| v.to_string())
            };
            let t = |n| r.get::<_, Option<String>>(n).unwrap_or_default();
            let d = |n| r.get::<_, Option<f64>>(n).map_or(String::new(), float_repr);
            let ts = parse_ts(&r.get::<_, String>(0))?.iso();
            out += &csv_line(&[
                ts,
                i(1),
                i(2),
                i(3),
                t(4),
                t(5),
                t(6),
                i(7),
                d(8),
                d(9),
                d(10),
                d(11),
                d(12),
                i(13),
                i(14),
                i(15),
            ]);
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, out)?;
        Ok(rows.len())
    }
}

/// Python `csv.writer` defaults: QUOTE_MINIMAL, `\r\n` line terminator.
pub fn csv_line(fields: &[String]) -> String {
    let q = |f: &String| {
        if f.contains([',', '"', '\r', '\n']) {
            format!("\"{}\"", f.replace('"', "\"\""))
        } else {
            f.clone()
        }
    };
    format!("{}\r\n", fields.iter().map(q).collect::<Vec<_>>().join(","))
}
