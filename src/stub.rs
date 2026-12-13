//! CPU `StubArchitect` (port of `architect/stub.py`): proposes safe, reviewable SQL without a model.
//! The id and timestamp are parameters so output is reproducible; persistence is not ported.

use crate::models::WorkloadSnapshot;
use crate::ts::Ts;
use serde_json::{json, Value};

pub fn generate_recommendation(snapshots: &[WorkloadSnapshot], id: &str, now: Ts) -> Value {
    // max() keeps the FIRST maximal element
    let mut top: Option<&WorkloadSnapshot> = None;
    for s in snapshots {
        if top.is_none_or(|t| s.impact_score > t.impact_score) {
            top = Some(s);
        }
    }
    let example = top
        .and_then(|t| t.example_query.as_deref())
        .filter(|e| !e.is_empty());
    let (sql, title, rationale, rtype) = match (top, example) {
        (Some(t), Some(e)) => {
            let ex = e.trim().trim_end_matches(';');
            let qt = t.query_type.clone().unwrap_or_default();
            let sql = if qt.to_uppercase() == "SELECT" {
                format!("EXPLAIN (ANALYZE, BUFFERS) {ex};")
            } else {
                format!("EXPLAIN {ex};")
            };
            (
                sql,
                format!("Explain high-impact query ({})", t.query_type.as_deref().unwrap_or("None")),
                "Stub heuristic: highest impact_score query should be EXPLAINed before index changes.".to_string(),
                "query_rewrite",
            )
        }
        _ => (
            "SELECT version();".to_string(),
            "Stub health check".to_string(),
            "No workload snapshots available; emit a no-op health SQL for CI loop.".to_string(),
            "config_tuning",
        ),
    };
    json!({
        "recommendation_id": id,
        "recommendation_timestamp": now.iso(),
        "status": "pending",
        "priority": "medium",
        "recommendation_type": rtype,
        "title": title,
        "rationale": rationale,
        "config_patch": {"backend": "stub", "mlx": false},
        "risk_level": "low",
        "migration_sql": sql,
        "rollback_sql": "-- stub: no-op",
        "model_name": "stub-architect",
        "model_version": "0.1.0",
        "confidence_score": 0.4,
    })
}
