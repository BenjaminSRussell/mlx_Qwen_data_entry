//! Persistence of snapshots, recommendations and evaluation results (replaces the SQLAlchemy raw SQL in
//! `profiler.py`, `architect/store.py` and `eval_harness/harness.py`). Same tables, same SQL semantics.

use crate::db::{f, parse_ts, text, ts_param, Db};
use crate::evaluators::SloMetrics;
use crate::models::WorkloadSnapshot;
use crate::pyjson::{dumps, Opts};
use crate::ts::Ts;
use anyhow::Result;
use serde_json::{json, Value};

const SNAPSHOT_COLS: &str = "snapshot_timestamp::text, window_start::text, window_end::text, query_fingerprint, query_type, \
    query_source, example_query, execution_count, total_execution_time_ms::float8, avg_execution_time_ms::float8, \
    p50_latency_ms::float8, p95_latency_ms::float8, p99_latency_ms::float8, max_latency_ms::float8, min_latency_ms::float8, \
    avg_rows_returned::float8, avg_rows_scanned::float8, avg_buffer_hits::float8, avg_buffer_misses::float8, error_count, \
    error_rate::float8, impact_score::float8";

/// Upsert snapshots; a failing row is reported and skipped, as before. Returns the number saved.
pub fn save_snapshots(db: &Db, snaps: &[WorkloadSnapshot]) -> usize {
    const SQL: &str = "INSERT INTO qwen_dba.workload_snapshots (snapshot_timestamp, window_start, window_end, query_fingerprint, \
        query_type, query_source, example_query, execution_count, total_execution_time_ms, avg_execution_time_ms, p50_latency_ms, \
        p95_latency_ms, p99_latency_ms, max_latency_ms, min_latency_ms, avg_rows_returned, avg_rows_scanned, avg_buffer_hits, \
        avg_buffer_misses, error_count, error_rate, impact_score) VALUES ($1::text::timestamp, $2::text::timestamp, \
        $3::text::timestamp, $4, $5, $6, $7, $8::int4, $9::float8, $10::float8, $11::float8, $12::float8, $13::float8, $14::float8, \
        $15::float8, $16::float8, $17::float8, $18::float8, $19::float8, $20::int4, $21::float8, $22::float8) \
        ON CONFLICT (snapshot_timestamp, query_fingerprint, query_source) DO UPDATE SET execution_count = EXCLUDED.execution_count, \
        avg_execution_time_ms = EXCLUDED.avg_execution_time_ms, p95_latency_ms = EXCLUDED.p95_latency_ms, \
        impact_score = EXCLUDED.impact_score";
    let mut saved = 0;
    for s in snaps {
        let (a, b, c) = (
            ts_param(s.snapshot_timestamp),
            ts_param(s.window_start),
            ts_param(s.window_end),
        );
        let (count, errs) = (s.execution_count as i32, s.error_count as i32);
        let r = db.execute(
            SQL,
            &[
                &a,
                &b,
                &c,
                &s.query_fingerprint,
                &s.query_type,
                &s.query_source,
                &s.example_query,
                &count,
                &s.total_execution_time_ms,
                &s.avg_execution_time_ms,
                &s.p50_latency_ms,
                &s.p95_latency_ms,
                &s.p99_latency_ms,
                &s.max_latency_ms,
                &s.min_latency_ms,
                &s.avg_rows_returned,
                &s.avg_rows_scanned,
                &s.avg_buffer_hits,
                &s.avg_buffer_misses,
                &errs,
                &s.error_rate,
                &s.impact_score,
            ],
        );
        match r {
            Ok(_) => saved += 1,
            Err(e) => eprintln!("Error saving snapshot: {e}"),
        }
    }
    saved
}

pub fn load_recent_workload_snapshots(db: &Db, limit: i64) -> Result<Vec<WorkloadSnapshot>> {
    let rows = db.query(
        &format!("SELECT {SNAPSHOT_COLS} FROM qwen_dba.workload_snapshots ORDER BY impact_score DESC LIMIT $1"),
        &[&limit],
    )?;
    rows.iter()
        .map(|r| {
            Ok(WorkloadSnapshot {
                snapshot_timestamp: parse_ts(&r.get::<_, String>(0))?,
                window_start: parse_ts(&r.get::<_, String>(1))?,
                window_end: parse_ts(&r.get::<_, String>(2))?,
                query_fingerprint: r.get(3),
                query_type: text(r, 4)?,
                query_source: text(r, 5)?.unwrap_or_default(),
                example_query: text(r, 6)?,
                execution_count: i64::from(r.get::<_, i32>(7)),
                total_execution_time_ms: f(r, 8)?.unwrap_or(0.0),
                avg_execution_time_ms: f(r, 9)?.unwrap_or(0.0),
                p50_latency_ms: f(r, 10)?,
                p95_latency_ms: f(r, 11)?,
                p99_latency_ms: f(r, 12)?,
                max_latency_ms: f(r, 13)?,
                min_latency_ms: f(r, 14)?,
                avg_rows_returned: f(r, 15)?,
                avg_rows_scanned: f(r, 16)?,
                avg_buffer_hits: f(r, 17)?,
                avg_buffer_misses: f(r, 18)?,
                error_count: i64::from(r.try_get::<_, Option<i32>>(19)?.unwrap_or(0)),
                error_rate: f(r, 20)?.unwrap_or(0.0),
                impact_score: f(r, 21)?.unwrap_or(0.0),
            })
        })
        .collect()
}

fn jtext(v: &Value) -> String {
    dumps(
        v,
        Opts {
            indent: None,
            sort_keys: false,
            ensure_ascii: true,
        },
    )
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_string)
}

fn n(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(Value::as_f64)
}

/// Insert a recommendation (the JSON the stub / architect produces). Returns false (and reports) on error.
pub fn save_recommendation(db: &Db, r: &Value) -> bool {
    const SQL: &str = "INSERT INTO qwen_dba.recommendations (recommendation_id, recommendation_timestamp, status, priority, \
        recommendation_type, title, rationale, config_patch, expected_effects, expected_latency_improvement_percent, \
        expected_cost_reduction_percent, risk_level, risk_notes, migration_sql, rollback_sql, model_name, model_version, \
        confidence_score) VALUES ($1, $2::text::timestamp, $3, $4, $5, $6, $7, $8::text::jsonb, $9::text::jsonb, $10::float8, \
        $11::float8, $12, $13, $14, $15, $16, $17, $18::float8)";
    let ts = r
        .get("recommendation_timestamp")
        .and_then(Value::as_str)
        .and_then(|x| Ts::from_iso(x).ok())
        .unwrap_or_else(Ts::now);
    let tsp = ts_param(ts);
    let empty = json!({});
    let patch = jtext(r.get("config_patch").unwrap_or(&empty));
    let effects = jtext(r.get("expected_effects").unwrap_or(&empty));
    let res = db.execute(
        SQL,
        &[
            &s(r, "recommendation_id"),
            &tsp,
            &s(r, "status").unwrap_or_else(|| "pending".into()),
            &s(r, "priority").unwrap_or_else(|| "medium".into()),
            &s(r, "recommendation_type"),
            &s(r, "title"),
            &s(r, "rationale"),
            &patch,
            &effects,
            &n(r, "expected_latency_improvement_percent"),
            &n(r, "expected_cost_reduction_percent"),
            &s(r, "risk_level").unwrap_or_else(|| "medium".into()),
            &s(r, "risk_notes"),
            &s(r, "migration_sql"),
            &s(r, "rollback_sql"),
            &s(r, "model_name"),
            &s(r, "model_version"),
            &n(r, "confidence_score"),
        ],
    );
    match res {
        Ok(_) => true,
        Err(e) => {
            eprintln!("Error saving recommendation: {e}");
            false
        }
    }
}

/// Insert an evaluation result (JSON shaped like the pydantic `EvalResult`). Returns false on error.
pub fn save_eval_result(db: &Db, r: &Value) -> bool {
    const SQL: &str = "INSERT INTO qwen_dba.eval_results (eval_timestamp, eval_type, environment, config_version, metrics, \
        overall_score, p95_latency_ms, p99_latency_ms, error_rate, rag_mrr, rag_precision_at_k, rag_recall_at_k, slo_passed, \
        slo_violations, test_count, passed_count, failed_count, notes) VALUES ($1::text::timestamp, $2, $3, $4, $5::text::jsonb, \
        $6::float8, $7::float8, $8::float8, $9::float8, $10::float8, $11::float8, $12::float8, $13, $14::text::jsonb, \
        $15::int4, $16::int4, $17::int4, $18)";
    let ts = r
        .get("eval_timestamp")
        .and_then(Value::as_str)
        .and_then(|x| Ts::from_iso(x).ok())
        .unwrap_or_else(Ts::now);
    let tsp = ts_param(ts);
    let empty = json!({});
    let metrics = jtext(r.get("metrics").unwrap_or(&empty));
    let viol = jtext(r.get("slo_violations").unwrap_or(&empty));
    let i = |k: &str| r.get(k).and_then(Value::as_i64).map(|x| x as i32);
    let res = db.execute(
        SQL,
        &[
            &tsp,
            &s(r, "eval_type"),
            &s(r, "environment").unwrap_or_else(|| "production".into()),
            &s(r, "config_version"),
            &metrics,
            &n(r, "overall_score"),
            &n(r, "p95_latency_ms"),
            &n(r, "p99_latency_ms"),
            &n(r, "error_rate"),
            &n(r, "rag_mrr"),
            &n(r, "rag_precision_at_k"),
            &n(r, "rag_recall_at_k"),
            &r.get("slo_passed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            &viol,
            &i("test_count"),
            &i("passed_count"),
            &i("failed_count"),
            &s(r, "notes"),
        ],
    );
    match res {
        Ok(_) => true,
        Err(e) => {
            eprintln!("Error saving evaluation result: {e}");
            false
        }
    }
}

/// Averages over the last hour of snapshots. As in the Python, an empty table yields all-zero metrics
/// (the aggregate query always returns one row), never `None`.
pub fn recent_workload_metrics(db: &Db) -> Result<Option<SloMetrics>> {
    let rows = db.query(
        "SELECT AVG(p95_latency_ms)::float8, AVG(p99_latency_ms)::float8, AVG(error_rate)::float8, \
         SUM(execution_count)::int8, SUM(error_count)::int8 FROM qwen_dba.workload_snapshots \
         WHERE snapshot_timestamp >= NOW() - INTERVAL '1 hour'",
        &[],
    )?;
    let Some(r) = rows.first() else {
        return Ok(None);
    };
    let g = |i| -> Result<f64> { Ok(f(r, i)?.filter(|v| *v != 0.0).unwrap_or(0.0)) };
    let gi = |i| -> Result<i64> { Ok(r.try_get::<_, Option<i64>>(i)?.unwrap_or(0)) };
    Ok(Some(SloMetrics {
        avg_p95_latency: g(0)?,
        avg_p99_latency: g(1)?,
        avg_error_rate: g(2)?,
        total_queries: gi(3)?,
        total_errors: gi(4)?,
    }))
}

/// Row counts shown by `status`.
pub fn status_counts(db: &Db) -> Result<[(String, i64); 4]> {
    let c = |sql: &str| -> Result<i64> { Ok(db.query(sql, &[])?[0].get::<_, i64>(0)) };
    Ok([
        (
            "Workload Snapshots".into(),
            c("SELECT COUNT(*) FROM qwen_dba.workload_snapshots")?,
        ),
        (
            "Evaluation Results".into(),
            c("SELECT COUNT(*) FROM qwen_dba.eval_results")?,
        ),
        (
            "Recommendations".into(),
            c("SELECT COUNT(*) FROM qwen_dba.recommendations")?,
        ),
        (
            "Pending Recommendations".into(),
            c("SELECT COUNT(*) FROM qwen_dba.recommendations WHERE status = 'pending'")?,
        ),
    ])
}
