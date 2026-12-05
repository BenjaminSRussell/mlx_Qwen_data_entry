//! Data models (ports of the pydantic models in `common/models.py` that the pure logic needs).

use crate::pyjson::py_str;
use crate::ts::Ts;
use anyhow::{anyhow, Result};
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, PartialEq)]
pub struct QueryLog {
    pub timestamp: Ts,
    pub query: String,
    pub query_fingerprint: Option<String>,
    pub query_type: Option<String>,
    pub execution_time_ms: f64,
    pub rows_returned: Option<i64>,
    pub rows_scanned: Option<i64>,
    pub buffer_hits: Option<i64>,
    pub buffer_misses: Option<i64>,
    pub success: bool,
    pub error_message: Option<String>,
    pub source: String,
    pub database: Option<String>,
    pub user: Option<String>,
}

impl QueryLog {
    pub fn new(timestamp: Ts, query: String, execution_time_ms: f64, source: &str) -> Self {
        QueryLog {
            timestamp,
            query,
            query_fingerprint: None,
            query_type: None,
            execution_time_ms,
            rows_returned: None,
            rows_scanned: None,
            buffer_hits: None,
            buffer_misses: None,
            success: true,
            error_message: None,
            source: source.to_string(),
            database: None,
            user: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkloadSnapshot {
    pub snapshot_timestamp: Ts,
    pub window_start: Ts,
    pub window_end: Ts,
    pub query_fingerprint: String,
    pub query_type: Option<String>,
    pub query_source: String,
    pub example_query: Option<String>,
    pub execution_count: i64,
    pub total_execution_time_ms: f64,
    pub avg_execution_time_ms: f64,
    pub p50_latency_ms: Option<f64>,
    pub p95_latency_ms: Option<f64>,
    pub p99_latency_ms: Option<f64>,
    pub max_latency_ms: Option<f64>,
    pub min_latency_ms: Option<f64>,
    pub avg_rows_returned: Option<f64>,
    pub avg_rows_scanned: Option<f64>,
    pub avg_buffer_hits: Option<f64>,
    pub avg_buffer_misses: Option<f64>,
    pub error_count: i64,
    pub error_rate: f64,
    pub impact_score: f64,
}

fn opt_f(v: Option<f64>) -> Value {
    v.map_or(Value::Null, |x| json!(x))
}
fn opt_s(v: &Option<String>) -> Value {
    v.as_ref().map_or(Value::Null, |x| json!(x))
}

impl WorkloadSnapshot {
    /// Same key order as pydantic `model_dump(mode="json")`.
    pub fn to_json(&self) -> Value {
        json!({
            "snapshot_timestamp": self.snapshot_timestamp.iso(), "window_start": self.window_start.iso(),
            "window_end": self.window_end.iso(), "query_fingerprint": self.query_fingerprint,
            "query_type": opt_s(&self.query_type), "query_source": self.query_source, "example_query": opt_s(&self.example_query),
            "execution_count": self.execution_count, "total_execution_time_ms": self.total_execution_time_ms,
            "avg_execution_time_ms": self.avg_execution_time_ms, "p50_latency_ms": opt_f(self.p50_latency_ms),
            "p95_latency_ms": opt_f(self.p95_latency_ms), "p99_latency_ms": opt_f(self.p99_latency_ms),
            "max_latency_ms": opt_f(self.max_latency_ms), "min_latency_ms": opt_f(self.min_latency_ms),
            "avg_rows_returned": opt_f(self.avg_rows_returned), "avg_rows_scanned": opt_f(self.avg_rows_scanned),
            "avg_buffer_hits": opt_f(self.avg_buffer_hits), "avg_buffer_misses": opt_f(self.avg_buffer_misses),
            "error_count": self.error_count, "error_rate": self.error_rate, "impact_score": self.impact_score,
        })
    }

    pub fn from_json(v: &Value) -> Result<Self> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let f = |k: &str| v.get(k).and_then(Value::as_f64);
        let ts =
            |k: &str| -> Result<Ts> { Ts::from_iso(&s(k).ok_or_else(|| anyhow!("missing {k}"))?) };
        Ok(WorkloadSnapshot {
            snapshot_timestamp: ts("snapshot_timestamp")?,
            window_start: ts("window_start")?,
            window_end: ts("window_end")?,
            query_fingerprint: s("query_fingerprint")
                .ok_or_else(|| anyhow!("missing query_fingerprint"))?,
            query_type: s("query_type"),
            query_source: s("query_source").unwrap_or_else(|| "postgres".into()),
            example_query: s("example_query"),
            execution_count: v
                .get("execution_count")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            total_execution_time_ms: f("total_execution_time_ms").unwrap_or(0.0),
            avg_execution_time_ms: f("avg_execution_time_ms").unwrap_or(0.0),
            p50_latency_ms: f("p50_latency_ms"),
            p95_latency_ms: f("p95_latency_ms"),
            p99_latency_ms: f("p99_latency_ms"),
            max_latency_ms: f("max_latency_ms"),
            min_latency_ms: f("min_latency_ms"),
            avg_rows_returned: f("avg_rows_returned"),
            avg_rows_scanned: f("avg_rows_scanned"),
            avg_buffer_hits: f("avg_buffer_hits"),
            avg_buffer_misses: f("avg_buffer_misses"),
            error_count: v.get("error_count").and_then(Value::as_i64).unwrap_or(0),
            error_rate: f("error_rate").unwrap_or(0.0),
            impact_score: f("impact_score").unwrap_or(0.0),
        })
    }
}

#[derive(Debug, Clone)]
pub struct EvalResult {
    pub eval_timestamp: Ts,
    pub eval_type: String,
    pub overall_score: Option<f64>,
    pub p95_latency_ms: Option<f64>,
    pub p99_latency_ms: Option<f64>,
    pub rag_mrr: Option<f64>,
    pub slo_passed: bool,
    pub slo_violations: Map<String, Value>,
}

impl EvalResult {
    pub fn from_json(v: &Value) -> Result<Self> {
        let f = |k: &str| v.get(k).and_then(Value::as_f64);
        Ok(EvalResult {
            eval_timestamp: Ts::from_iso(
                v.get("eval_timestamp")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("missing eval_timestamp"))?,
            )?,
            eval_type: v
                .get("eval_type")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("missing eval_type"))?
                .to_string(),
            overall_score: f("overall_score"),
            p95_latency_ms: f("p95_latency_ms"),
            p99_latency_ms: f("p99_latency_ms"),
            rag_mrr: f("rag_mrr"),
            slo_passed: v
                .get("slo_passed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            slo_violations: v
                .get("slo_violations")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        })
    }
}

/// `str(value)` of a JSON scalar/container the way Python would print it.
pub fn pstr(v: &Value) -> String {
    py_str(v)
}
