//! Parity with the ORIGINAL Python implementation. `tests/golden/expected.json` is produced by
//! `tests/golden/gen_golden.py` running the unchanged code in `src/qwen_dba`.

use qwendba::aggregator::WorkloadAggregator;
use qwendba::evaluators::*;
use qwendba::fingerprint::QueryFingerprinter;
use qwendba::models::{EvalResult, QueryLog, WorkloadSnapshot};
use qwendba::parsers::parse_file;
use qwendba::prompt::PromptBuilder;
use qwendba::stub::generate_recommendation;
use qwendba::ts::Ts;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn golden() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
}

fn expected() -> Value {
    serde_json::from_str(&std::fs::read_to_string(golden().join("expected.json")).unwrap()).unwrap()
}

fn fixed() -> Ts {
    Ts::from_iso("2026-03-04T05:06:07.890123").unwrap()
}

/// Recursive comparison: strings/ints/bools/null exact; floats bit-exact (Python's
/// `statistics.mean` is exact-rational, ours is correctly rounded: at most 1 ulp apart).
fn same(a: &Value, b: &Value, path: &str) {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            if x.is_f64() || y.is_f64() {
                let (x, y) = (x.as_f64().unwrap(), y.as_f64().unwrap());
                assert!((x - y).abs() == 0.0, "{path}: {x} vs {y}");
            } else {
                assert_eq!(x, y, "{path}");
            }
        }
        (Value::Array(x), Value::Array(y)) => {
            assert_eq!(x.len(), y.len(), "{path}: length");
            for (i, (p, q)) in x.iter().zip(y).enumerate() {
                same(p, q, &format!("{path}[{i}]"));
            }
        }
        (Value::Object(x), Value::Object(y)) => {
            let kx: Vec<_> = x.keys().collect();
            let ky: Vec<_> = y.keys().collect();
            assert_eq!(kx, ky, "{path}: keys");
            for (k, v) in x {
                same(v, &y[k], &format!("{path}.{k}"));
            }
        }
        _ => assert_eq!(a, b, "{path}"),
    }
}

fn log_json(l: &QueryLog) -> Value {
    let o = |v: Option<i64>| v.map_or(Value::Null, |x| json!(x));
    let s = |v: &Option<String>| v.as_ref().map_or(Value::Null, |x| json!(x));
    json!({
        "timestamp": l.timestamp.iso(), "query": l.query, "query_fingerprint": s(&l.query_fingerprint),
        "query_type": s(&l.query_type), "execution_time_ms": l.execution_time_ms, "rows_returned": o(l.rows_returned),
        "rows_scanned": o(l.rows_scanned), "buffer_hits": o(l.buffer_hits), "buffer_misses": o(l.buffer_misses),
        "success": l.success, "error_message": s(&l.error_message), "source": l.source,
        "database": s(&l.database), "user": s(&l.user),
    })
}

/// The Python keeps timezone-aware values aware; we normalise to naive UTC, so compare instants.
fn normalise_ts(mut v: Value) -> Value {
    if let Some(t) = v["timestamp"].as_str().and_then(|s| Ts::from_iso(s).ok()) {
        v["timestamp"] = json!(t.iso());
    }
    v
}

#[test]
fn fingerprints_match_python() {
    let exp = expected();
    let cases = exp["fingerprints"].as_array().unwrap();
    assert!(cases.len() > 60);
    for c in cases {
        let flag = |k: &str| c["flags"].get(k).and_then(Value::as_bool).unwrap_or(true);
        let f = QueryFingerprinter {
            normalize_literals: flag("normalize_literals"),
            normalize_whitespace: flag("normalize_whitespace"),
            case_insensitive: flag("case_insensitive"),
        };
        let sql = c["sql"].as_str().unwrap();
        assert_eq!(
            f.fingerprint(sql),
            c["fingerprint"].as_str().unwrap(),
            "fingerprint {sql:?} {}",
            c["flags"]
        );
        assert_eq!(
            f.get_query_hash(sql),
            c["hash"].as_str().unwrap(),
            "hash {sql:?}"
        );
        assert_eq!(json!(f.extract_query_type(sql)), c["type"], "type {sql:?}");
        assert_eq!(json!(f.extract_tables(sql)), c["tables"], "tables {sql:?}");
    }
}

#[test]
fn parsers_match_python() {
    let exp = expected();
    for (name, file, st, fmt) in [
        ("pg", "pg_log.txt", "postgres_logs", "text"),
        ("json", "app.jsonl", "application_logs", "json"),
        ("vec", "vec.jsonl", "vector_logs", "json"),
    ] {
        let got: Vec<Value> = parse_file(&golden().join(file), st, fmt, fixed())
            .unwrap()
            .iter()
            .map(log_json)
            .collect();
        let want: Vec<Value> = exp["parsed"][name]
            .as_array()
            .unwrap()
            .iter()
            .cloned()
            .map(normalise_ts)
            .collect();
        same(&Value::Array(got), &Value::Array(want), name);
    }
}

#[test]
fn aggregation_matches_python() {
    let exp = expected();
    for c in exp["aggregate"].as_array().unwrap() {
        let mut logs = parse_file(
            &golden().join("workload.jsonl"),
            "application_logs",
            "json",
            fixed(),
        )
        .unwrap();
        let agg = WorkloadAggregator {
            window_minutes: c["window"].as_i64().unwrap(),
            min_query_count: c["min_count"].as_u64().unwrap() as usize,
            ..Default::default()
        };
        let got: Vec<Value> = agg
            .aggregate(&mut logs, fixed())
            .iter()
            .map(WorkloadSnapshot::to_json)
            .collect();
        same(
            &Value::Array(got),
            &c["snapshots"],
            &format!("window={} min={}", c["window"], c["min_count"]),
        );
    }
}

#[test]
fn prompts_match_python_byte_for_byte() {
    let exp = expected();
    assert_eq!(
        PromptBuilder::default().build_system_prompt(),
        exp["system_prompt"].as_str().unwrap()
    );
    let snaps: Vec<WorkloadSnapshot> = exp["snapshots_for_prompt"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| WorkloadSnapshot::from_json(v).unwrap())
        .collect();
    let evals: Vec<EvalResult> = exp["evals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| EvalResult::from_json(v).unwrap())
        .collect();
    let schema = json!({"tables": (0..1).map(|_| json!({"name": "users", "columns": (0..7).map(|i| json!({"name": format!("c{i}"), "type": "int"})).collect::<Vec<_>>()})).chain([json!({"name": "t2"})]).collect::<Vec<_>>(),
        "indexes": (0..22).map(|i| json!({"name": format!("ix{i}"), "table": "users"})).collect::<Vec<_>>()});
    let config: Value = serde_json::from_str(
        r#"{"shared_buffers": "4GB", "jit": false, "work_mem": 64, "x": null, "r": 0.5}"#,
    )
    .unwrap();
    for (i, c) in exp["prompts"].as_array().unwrap().iter().enumerate() {
        let b = &c["builder"];
        let mut pb = PromptBuilder::default();
        if let Some(n) = b.get("max_workload_entries").and_then(Value::as_u64) {
            pb.max_workload_entries = n as usize;
        }
        if b.get("include_workload_stats") == Some(&json!(false)) {
            pb.include_workload_stats = false;
        }
        if b.get("include_schema") == Some(&json!(false)) {
            pb.include_schema = false;
        }
        if b.get("include_current_config") == Some(&json!(false)) {
            pb.include_current_config = false;
        }
        let empty = c.get("snapshots").is_some();
        let focus: Vec<String> = c["focus"]
            .as_array()
            .map(|a| a.iter().map(|x| x.as_str().unwrap().to_string()).collect())
            .unwrap_or_default();
        let got = pb.build_analysis_prompt(
            if empty { &[] } else { &snaps },
            if c["has_evals"] == json!(true) {
                &evals
            } else {
                &[]
            },
            (c["has_schema"] == json!(true)).then_some(&schema),
            (c["has_config"] == json!(true)).then_some(&config),
            &focus,
            fixed(),
        );
        assert_eq!(got, c["prompt"].as_str().unwrap(), "prompt case {i}");
    }
}

#[test]
fn rag_and_slo_match_python() {
    let exp = expected();
    let ds: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(golden().join("rag.json")).unwrap()).unwrap();
    assert_eq!(calculate_mrr(&ds), exp["rag"]["mrr"].as_f64().unwrap());
    assert_eq!(
        calculate_precision_at_k(&ds, 3),
        exp["rag"]["p3"].as_f64().unwrap()
    );
    assert_eq!(
        calculate_recall_at_k(&ds, 3),
        exp["rag"]["r3"].as_f64().unwrap()
    );
    same(&evaluate_rag(&ds), &exp["rag"]["metrics"], "rag.metrics");
    same(&evaluate_rag(&[]), &exp["rag"]["empty"], "rag.empty");
    let sample = load_dataset(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("examples")
            .join("sample_rag_dataset.json"),
    )
    .unwrap();
    same(&evaluate_rag(&sample), &exp["rag_sample"], "rag.sample");
    for (i, c) in exp["slo"].as_array().unwrap().iter().enumerate() {
        let m = &c["metrics"];
        let sm = SloMetrics {
            avg_p95_latency: m["avg_p95_latency"].as_f64().unwrap(),
            avg_p99_latency: m["avg_p99_latency"].as_f64().unwrap(),
            avg_error_rate: m["avg_error_rate"].as_f64().unwrap(),
            total_queries: m["total_queries"].as_i64().unwrap(),
            total_errors: m["total_errors"].as_i64().unwrap(),
        };
        same(
            &evaluate_slo(Some(&sm), &SloThresholds::default()),
            &c["result"],
            &format!("slo[{i}]"),
        );
    }
}

#[test]
fn stub_recommendations_match_python() {
    let exp = expected();
    for (i, c) in exp["stub"].as_array().unwrap().iter().enumerate() {
        let snaps: Vec<WorkloadSnapshot> = c["snapshots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| WorkloadSnapshot::from_json(v).unwrap())
            .collect();
        let got = generate_recommendation(&snaps, "12345678-1234-5678-1234-567812345678", fixed());
        let want = &c["recommendation"];
        // the Python model also dumps empty tracking fields; compare every field the stub sets
        for (k, v) in got.as_object().unwrap() {
            same(v, &want[k], &format!("stub[{i}].{k}"));
        }
    }
}
