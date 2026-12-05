//! Profiler orchestration around `pg_stat_statements` (port of the pgss paths of `profiler/profiler.py`)
//! and the evaluation harness (`eval_harness/harness.py`). Config-file loading is not ported: settings are
//! plain structs filled from CLI flags.

use crate::db::Db;
use crate::evaluators::{evaluate_rag, evaluate_slo, load_dataset, SloThresholds};
use crate::fingerprint::QueryFingerprinter;
use crate::models::WorkloadSnapshot;
use crate::pgss::{
    delta_rows, rows_to_snapshots, PgStatStatementsSource, StatSnapshotStore, StatementRow,
};
use crate::store;
use crate::ts::Ts;
use anyhow::Result;
use serde_json::{json, Value};
use std::path::Path;

#[derive(Debug, Clone)]
pub struct PgssSettings {
    pub min_calls: i64,
    pub current_database_only: bool,
    pub use_deltas: bool,
    pub store_history: bool,
    pub retention_days: f64,
    pub reset_after_read: bool,
}

impl Default for PgssSettings {
    fn default() -> Self {
        PgssSettings {
            min_calls: 1,
            current_database_only: true,
            use_deltas: true,
            store_history: true,
            retention_days: 30.0,
            reset_after_read: false,
        }
    }
}

/// A capture waiting for the snapshots to be saved before it is recorded.
pub struct PendingCapture {
    pub rows: Vec<StatementRow>,
    pub captured_at: Ts,
}

/// Read pg_stat_statements from `target` and map it to workload snapshots (using deltas against the previous
/// stored capture in `metrics` when enabled).
pub fn snapshots_from_pg_stat_statements(
    metrics: &Db,
    target: &Db,
    s: &PgssSettings,
    now: Ts,
) -> Result<(Vec<WorkloadSnapshot>, PendingCapture)> {
    let source = PgStatStatementsSource::new(target, s.min_calls, s.current_database_only);
    let rows = source.fetch()?;
    let mut window_start = source.stats_reset_at().unwrap_or(now);
    let mut previous = None;
    if s.use_deltas && s.store_history {
        let store = StatSnapshotStore::new(metrics);
        match store.latest_capture(Some(now)).and_then(|prev| match prev {
            Some(ts) => Ok(Some((ts, store.load_capture(ts)?))),
            None => Ok(None),
        }) {
            Ok(Some((ts, cap))) => {
                window_start = ts;
                previous = Some(cap);
            }
            Ok(None) => {}
            Err(e) => eprintln!(
                "No pg_stat_statements history for deltas ({e}); using cumulative counters"
            ),
        }
    }
    let window_rows = if s.use_deltas {
        delta_rows(&rows, previous.as_ref())
    } else {
        rows.clone()
    };
    let snaps = rows_to_snapshots(
        &window_rows,
        &QueryFingerprinter::default(),
        now,
        window_start.min(now),
        now,
        s.min_calls,
    );
    Ok((
        snaps,
        PendingCapture {
            rows,
            captured_at: now,
        },
    ))
}

/// After snapshots are saved: record the capture, prune history, optionally reset the counters.
pub fn commit_pending_capture(
    metrics: &Db,
    target: &Db,
    s: &PgssSettings,
    p: PendingCapture,
) -> Result<(usize, i64)> {
    let (mut saved, mut pruned) = (0, 0);
    if s.store_history {
        let store = StatSnapshotStore::new(metrics);
        saved = store.save(&p.rows, p.captured_at)?;
        pruned = store.prune(Some(s.retention_days), None, None)?;
    }
    if s.reset_after_read {
        PgStatStatementsSource::new(target, s.min_calls, s.current_database_only).reset()?;
    }
    Ok((saved, pruned))
}

/// Store one pg_stat_statements capture in `qwen_dba.stat_snapshots` (no workload snapshots).
pub fn capture_stat_history(metrics: &Db, target: &Db, s: &PgssSettings) -> Result<usize> {
    let rows = PgStatStatementsSource::new(target, s.min_calls, s.current_database_only).fetch()?;
    let store = StatSnapshotStore::new(metrics);
    let saved = store.save(&rows, Ts::now())?;
    store.prune(Some(s.retention_days), None, None)?;
    Ok(saved)
}

// ------------------------------------------------------------------ evaluation harness

pub struct HarnessOptions<'a> {
    pub rag_dataset: Option<&'a Path>,
    pub slo: SloThresholds,
    pub business_metric: Option<&'a str>,
}

/// Run the configured evaluations and persist each result. Returns the result JSON documents.
pub fn run_all_evaluations(metrics_db: &Db, o: &HarnessOptions, now: Ts) -> Result<Vec<Value>> {
    let mut results = Vec::new();
    if let Some(path) = o.rag_dataset {
        let m = evaluate_rag(&load_dataset(path)?);
        let r = json!({
            "eval_timestamp": now.iso(), "eval_type": "rag_accuracy", "metrics": m, "rag_mrr": m.get("mrr"),
            "rag_precision_at_k": m.get("precision_at_10"), "rag_recall_at_k": m.get("recall_at_10"),
            "test_count": m.get("test_count"), "overall_score": m.get("mrr"), "slo_passed": false,
        });
        store::save_eval_result(metrics_db, &r);
        results.push(r);
    }
    let sm = store::recent_workload_metrics(metrics_db)?;
    let m = evaluate_slo(sm.as_ref(), &o.slo);
    let r = json!({
        "eval_timestamp": now.iso(), "eval_type": "slo_check", "metrics": m, "p95_latency_ms": m.get("p95_latency_ms"),
        "p99_latency_ms": m.get("p99_latency_ms"), "error_rate": m.get("error_rate"),
        "slo_passed": m.get("slo_passed").and_then(Value::as_bool).unwrap_or(false),
        "slo_violations": m.get("violations").cloned().unwrap_or_else(|| json!({})),
    });
    store::save_eval_result(metrics_db, &r);
    results.push(r);
    if let Some(name) = o.business_metric {
        // placeholder metric, exactly as the Python evaluator
        let m = json!({"metric_name": name, "score": 0.85, "sample_size": 1000, "note": "Placeholder implementation - customize for your business metrics"});
        let r = json!({"eval_timestamp": now.iso(), "eval_type": "business_metrics", "metrics": m, "overall_score": 0.85, "slo_passed": false});
        store::save_eval_result(metrics_db, &r);
        results.push(r);
    }
    Ok(results)
}
