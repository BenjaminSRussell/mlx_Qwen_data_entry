//! Prompt builder (port of `architect/prompt_builder.py`). The wall-clock date is a parameter so output
//! is reproducible.

use crate::models::{EvalResult, WorkloadSnapshot};
use crate::pyjson::{py_repr, py_str};
use crate::ts::Ts;
use serde_json::Value;

pub const SYSTEM_PROMPT: &str = include_str!("system_prompt.txt");
const TASK_PROMPT: &str = include_str!("task_prompt.txt");

/// Python `format(n, ',')` for integers.
pub fn commas_int(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

/// Python `format(x, ',.Nf')`.
pub fn commas_float(x: f64, prec: usize) -> String {
    let s = format!("{:.*}", prec, x.abs());
    let (int, frac) = s
        .split_once('.')
        .map_or((s.as_str(), None), |(a, b)| (a, Some(b)));
    let grouped = commas_int(int.parse::<i64>().unwrap_or(0));
    let body = match frac {
        Some(f) => format!("{grouped}.{f}"),
        None => grouped,
    };
    if x.is_sign_negative() && x != 0.0 {
        format!("-{body}")
    } else {
        body
    }
}

fn head_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

pub struct PromptBuilder {
    pub include_schema: bool,
    pub include_workload_stats: bool,
    pub include_current_config: bool,
    pub max_workload_entries: usize,
}

impl Default for PromptBuilder {
    fn default() -> Self {
        PromptBuilder {
            include_schema: true,
            include_workload_stats: true,
            include_current_config: true,
            max_workload_entries: 50,
        }
    }
}

impl PromptBuilder {
    pub fn build_system_prompt(&self) -> &'static str {
        SYSTEM_PROMPT
    }

    pub fn build_workload_summary(&self, snapshots: &[WorkloadSnapshot]) -> String {
        if snapshots.is_empty() {
            return "No workload data available.".into();
        }
        let mut top: Vec<&WorkloadSnapshot> = snapshots.iter().collect();
        top.sort_by(|a, b| b.impact_score.total_cmp(&a.impact_score));
        top.truncate(self.max_workload_entries);
        let mut s = String::from("## Workload Summary\n\n");
        s += &format!("Total query patterns analyzed: {}\n", snapshots.len());
        s += &format!("Showing top {} by impact score:\n\n", top.len());
        for (i, sn) in top.iter().enumerate() {
            s += &format!("### Query Pattern {}\n", i + 1);
            s += &format!(
                "- Fingerprint: `{}...`\n",
                head_chars(&sn.query_fingerprint, 100)
            );
            s += &format!("- Type: {}\n", sn.query_type.as_deref().unwrap_or("None"));
            s += &format!("- Source: {}\n", sn.query_source);
            s += &format!("- Executions: {}\n", commas_int(sn.execution_count));
            s += &format!("- P95 Latency: {:.2}ms\n", sn.p95_latency_ms.unwrap_or(0.0));
            s += &format!("- P99 Latency: {:.2}ms\n", sn.p99_latency_ms.unwrap_or(0.0));
            s += &format!("- Impact Score: {}\n", commas_float(sn.impact_score, 0));
            if let Some(v) = sn.avg_rows_returned.filter(|v| *v != 0.0) {
                s += &format!("- Avg Rows Returned: {v:.0}\n");
            }
            if let Some(v) = sn.avg_rows_scanned.filter(|v| *v != 0.0) {
                s += &format!("- Avg Rows Scanned: {v:.0}\n");
            }
            if sn.error_rate > 0.0 {
                s += &format!("- Error Rate: {:.2}%\n", sn.error_rate * 100.0);
            }
            s += &format!(
                "- Example Query: `{}...`\n\n",
                head_chars(sn.example_query.as_deref().unwrap_or(""), 200)
            );
        }
        s
    }

    pub fn build_eval_summary(&self, results: &[EvalResult]) -> String {
        if results.is_empty() {
            return "No evaluation results available.".into();
        }
        let mut s = String::from("## Evaluation Results\n\n");
        for r in results {
            s += &format!(
                "### {}\n- Timestamp: {}\n",
                r.eval_type,
                r.eval_timestamp.py_str()
            );
            let nz = |v: Option<f64>| v.filter(|x| *x != 0.0);
            if let Some(v) = nz(r.overall_score) {
                s += &format!("- Overall Score: {v:.4}\n");
            }
            if let Some(v) = nz(r.p95_latency_ms) {
                s += &format!("- P95 Latency: {v:.2}ms\n");
            }
            if let Some(v) = nz(r.p99_latency_ms) {
                s += &format!("- P99 Latency: {v:.2}ms\n");
            }
            if let Some(v) = nz(r.rag_mrr) {
                s += &format!("- RAG MRR: {v:.4}\n");
            }
            s += &format!(
                "- SLO Status: {}\n",
                if r.slo_passed { "PASSED" } else { "FAILED" }
            );
            if !r.slo_violations.is_empty() {
                let keys: Vec<Value> = r
                    .slo_violations
                    .keys()
                    .map(|k| Value::String(k.clone()))
                    .collect();
                s += &format!("- SLO Violations: {}\n", py_repr(&Value::Array(keys)));
            }
            s.push('\n');
        }
        s
    }

    pub fn build_schema_summary(&self, schema: Option<&Value>) -> String {
        let Some(info) = schema.filter(|v| self.include_schema && truthy(v)) else {
            return "## Database Schema\n\n(Schema information not provided)\n\n".into();
        };
        let mut s = String::from("## Database Schema\n\n");
        if let Some(tables) = info.get("tables").and_then(Value::as_array) {
            s += "### Tables\n";
            for t in tables {
                s += &format!("- {}\n", py_str(&t["name"]));
                if let Some(cols) = t.get("columns").and_then(Value::as_array) {
                    for c in cols.iter().take(5) {
                        s += &format!("  - {}: {}\n", py_str(&c["name"]), py_str(&c["type"]));
                    }
                }
            }
            s.push('\n');
        }
        if let Some(idx) = info.get("indexes").and_then(Value::as_array) {
            s += "### Existing Indexes\n";
            for i in idx.iter().take(20) {
                s += &format!("- {} on {}\n", py_str(&i["name"]), py_str(&i["table"]));
            }
            s.push('\n');
        }
        s
    }

    pub fn build_config_summary(&self, config: Option<&Value>) -> String {
        let Some(cfg) = config.filter(|v| self.include_current_config && truthy(v)) else {
            return "## Current Configuration\n\n(Configuration information not provided)\n\n"
                .into();
        };
        let mut s = String::from("## Current Configuration\n\n```yaml\n");
        if let Some(o) = cfg.as_object() {
            for (k, v) in o {
                s += &format!("{k}: {}\n", py_str(v));
            }
        }
        s += "```\n\n";
        s
    }

    pub fn build_analysis_prompt(
        &self,
        snapshots: &[WorkloadSnapshot],
        evals: &[EvalResult],
        schema: Option<&Value>,
        config: Option<&Value>,
        focus_areas: &[String],
        date: Ts,
    ) -> String {
        let mut p = String::from("# Database Performance Analysis Request\n\n");
        p += &format!("Date: {}\n\n", date.iso());
        if self.include_workload_stats {
            p += &self.build_workload_summary(snapshots);
        }
        if !evals.is_empty() {
            p += &self.build_eval_summary(evals);
        }
        if schema.is_some_and(truthy) {
            p += &self.build_schema_summary(schema);
        }
        if config.is_some_and(truthy) {
            p += &self.build_config_summary(config);
        }
        if !focus_areas.is_empty() {
            p += "## Focus Areas\n\n";
            for a in focus_areas {
                p += &format!("- {a}\n");
            }
            p.push('\n');
        }
        p += TASK_PROMPT;
        p
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}
