//! Behaviour tests for the pure logic (edge cases the golden fixtures do not exercise).

use qwendba::aggregator::{mean, py_sum, WorkloadAggregator};
use qwendba::evaluators::*;
use qwendba::fingerprint::QueryFingerprinter;
use qwendba::models::{EvalResult, QueryLog, WorkloadSnapshot};
use qwendba::parsers::{parse_json_text, parse_postgres_text, parse_vector_text};
use qwendba::prompt::{commas_float, commas_int, PromptBuilder};
use qwendba::stub::generate_recommendation;
use qwendba::ts::Ts;
use serde_json::{json, Value};

fn t(s: &str) -> Ts {
    Ts::from_iso(s).unwrap()
}

fn log(ts: &str, q: &str, ms: f64) -> QueryLog {
    QueryLog::new(t(ts), q.into(), ms, "postgres")
}

fn snap(q: &str, qt: &str, impact: f64) -> WorkloadSnapshot {
    WorkloadSnapshot {
        snapshot_timestamp: t("2026-01-01T00:00:00"),
        window_start: t("2026-01-01T00:00:00"),
        window_end: t("2026-01-01T01:00:00"),
        query_fingerprint: q.into(),
        query_type: Some(qt.into()),
        query_source: "postgres".into(),
        example_query: Some(q.into()),
        execution_count: 10,
        total_execution_time_ms: 10.0,
        avg_execution_time_ms: 1.0,
        p50_latency_ms: Some(1.0),
        p95_latency_ms: Some(2.0),
        p99_latency_ms: Some(3.0),
        max_latency_ms: Some(3.0),
        min_latency_ms: Some(0.5),
        avg_rows_returned: None,
        avg_rows_scanned: None,
        avg_buffer_hits: None,
        avg_buffer_misses: None,
        error_count: 0,
        error_rate: 0.0,
        impact_score: impact,
    }
}

// ---- timestamps ----
#[test]
fn ts_round_trips_iso_and_python_str() {
    let x = t("2025-01-09T12:34:56.789000");
    assert_eq!(x.iso(), "2025-01-09T12:34:56.789000");
    assert_eq!(x.py_str(), "2025-01-09 12:34:56.789000");
    assert_eq!(t("2025-01-09T12:34:56").iso(), "2025-01-09T12:34:56");
    assert_eq!(t("2025-01-09 12:34:56").py_str(), "2025-01-09 12:34:56");
}

#[test]
fn ts_converts_aware_values_to_naive_utc() {
    assert_eq!(t("2025-03-01T11:00:01+02:00").iso(), "2025-03-01T09:00:01");
    assert_eq!(t("2025-03-01T10:00:01Z").iso(), "2025-03-01T10:00:01");
}

#[test]
fn ts_rejects_impossible_dates() {
    assert!(Ts::from_iso("2025-02-30T00:00:00").is_err());
    assert!(Ts::from_iso("2025-13-01T00:00:00").is_err());
    assert!(Ts::from_iso("nonsense").is_err());
}

#[test]
fn ts_handles_leap_days_and_minus_minutes_across_midnight() {
    assert_eq!(t("2024-02-29T00:00:00").iso(), "2024-02-29T00:00:00");
    assert_eq!(
        t("2024-03-01T00:10:00").minus_minutes(20).iso(),
        "2024-02-29T23:50:00"
    );
}

// ---- fingerprint ----
#[test]
fn fingerprint_collapses_literals_and_whitespace() {
    let f = QueryFingerprinter::default();
    assert_eq!(
        f.fingerprint("SELECT *  FROM t WHERE id = 5"),
        f.fingerprint("select * from t where id = 99")
    );
    assert_ne!(
        f.fingerprint("SELECT a FROM t"),
        f.fingerprint("SELECT b FROM t")
    );
}

#[test]
fn fingerprint_keeps_quoted_identifiers_and_decimals() {
    let out = QueryFingerprinter::default()
        .fingerprint("SELECT \"Users\".id, 1.5 FROM \"Users\" WHERE name = 'x'");
    assert!(!out.contains("?.?") && !out.contains("1.5"));
    assert!(out.contains('?'));
}

#[test]
fn extract_tables_skips_extract_function_fields() {
    let tables = QueryFingerprinter::default()
        .extract_tables("SELECT EXTRACT(YEAR FROM created_at) FROM events");
    assert!(tables.contains(&"events".to_string()));
    assert!(!tables.contains(&"created_at".to_string()));
}

#[test]
fn query_type_of_empty_and_unknown_statements() {
    let f = QueryFingerprinter::default();
    assert_eq!(f.extract_query_type("  insert into t values (1)"), "INSERT");
    assert_eq!(f.extract_query_type(""), f.extract_query_type("   "));
}

// ---- parsers ----
#[test]
fn postgres_parser_handles_multiline_execute_and_tz() {
    let text = "2025-01-09 12:34:56.789 EST [12345] LOG:  duration: 12.3 ms  statement: SELECT id\nFROM users\nWHERE active = true\n2025-01-09 12:35:00.000 UTC [12346] LOG:  duration: 1.0 ms  execute <unnamed>: SELECT 1\n";
    let rows = parse_postgres_text(text, "postgres");
    assert_eq!(rows.len(), 2);
    assert!(rows[0].query.contains("FROM users") && rows[0].query.contains("pg_log_tz=EST"));
    assert!(rows[1].query.starts_with("SELECT 1"));
    assert_eq!(rows[0].execution_time_ms, 12.3);
}

#[test]
fn postgres_parser_skips_empty_statements_and_non_duration_lines() {
    let text = "2025-01-09 12:35:02.250 UTC [1] LOG:  duration: 5 ms  statement:   \n2025-01-09 12:35:03.250 UTC [1] LOG:  checkpoint starting\nrandom\n";
    assert!(parse_postgres_text(text, "postgres").is_empty());
}

#[test]
fn postgres_parser_handles_crlf_line_endings() {
    let text = "2025-01-09 12:34:56.789 UTC [1] LOG:  duration: 1.5 ms  statement: SELECT 1\r\n2025-01-09 12:34:57.789 UTC [1] LOG:  duration: 2.5 ms  statement: SELECT 2\r\n";
    assert_eq!(parse_postgres_text(text, "postgres").len(), 2);
}

#[test]
fn json_parser_picks_timestamp_and_duration_keys_and_skips_bad_lines() {
    let now = t("2030-01-01T00:00:00");
    let text = "{\"time\": \"2025-02-01 10:00:01\", \"query\": \"SELECT 2\", \"latency_ms\": 7}\nnot json\n\n[1,2]\n{\"query\": \"SELECT 3\"}\n";
    let rows = parse_json_text(text, "application", now);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].timestamp, t("2025-02-01T10:00:01"));
    assert_eq!(rows[0].execution_time_ms, 7.0);
    assert_eq!(
        rows[1].timestamp, now,
        "missing timestamp falls back to the supplied now"
    );
}

#[test]
fn json_parser_applies_pydantic_style_coercions() {
    let text = "{\"timestamp\": \"2025-02-01T10:00:04\", \"query\": \"q\", \"duration_ms\": \"3.5\", \"rows_returned\": \"5\", \"success\": \"no\"}\n";
    let r = &parse_json_text(text, "application", t("2030-01-01T00:00:00"))[0];
    assert_eq!(
        (r.execution_time_ms, r.rows_returned, r.success),
        (3.5, Some(5), false)
    );
}

#[test]
fn vector_parser_summarises_the_query_and_status() {
    let text = "{\"timestamp\": \"2025-03-01T10:00:00Z\", \"collection\": \"docs\", \"top_k\": 5, \"latency_ms\": 4.5, \"results_count\": 5, \"status\": \"success\"}\n{bad\n";
    let rows = parse_vector_text(text, t("2030-01-01T00:00:00"));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].query_type.as_deref(), Some("VECTOR_SEARCH"));
    assert!(rows[0].query.contains("\"query_vector\": \"[...]\"") && rows[0].success);
}

// ---- aggregator ----
#[test]
fn aggregation_orders_by_impact_and_drops_rare_patterns() {
    let mut logs = Vec::new();
    for i in 0..6 {
        logs.push(log(
            &format!("2025-05-01T12:0{i}:00"),
            "SELECT 1 FROM cheap WHERE a = 1",
            1.0,
        ));
        logs.push(log(
            &format!("2025-05-01T12:1{i}:00"),
            "SELECT 1 FROM costly WHERE a = 1",
            50.0,
        ));
    }
    logs.push(log("2025-05-01T12:30:00", "SELECT 1 FROM rare", 999.0));
    let s = WorkloadAggregator::default().aggregate(&mut logs, t("2025-05-01T13:00:00"));
    assert_eq!(s.len(), 2, "a pattern seen once is below min_query_count");
    assert!(s[0].example_query.as_deref().unwrap().contains("costly"));
    assert_eq!(s[0].execution_count, 6);
    assert_eq!(s[0].impact_score, 6.0 * 50.0);
}

#[test]
fn aggregation_of_nothing_is_nothing() {
    assert!(WorkloadAggregator::default()
        .aggregate(&mut [], t("2025-05-01T13:00:00"))
        .is_empty());
}

#[test]
fn aggregation_window_excludes_old_logs() {
    let mut logs: Vec<QueryLog> = (0..5)
        .map(|i| log(&format!("2025-05-01T12:0{i}:00"), "SELECT 1", 1.0))
        .collect();
    logs.extend((0..5).map(|i| log(&format!("2025-04-01T12:0{i}:00"), "SELECT 2", 1.0)));
    let s = WorkloadAggregator::default().aggregate(&mut logs, t("2025-05-01T13:00:00"));
    assert_eq!(s.len(), 1);
}

#[test]
fn error_rate_counts_failed_logs() {
    let mut logs: Vec<QueryLog> = (0..4)
        .map(|i| log(&format!("2025-05-01T12:0{i}:00"), "SELECT 1", 1.0))
        .collect();
    logs[0].success = false;
    let agg = WorkloadAggregator {
        min_query_count: 1,
        ..Default::default()
    };
    let s = agg.aggregate(&mut logs, t("2025-05-01T13:00:00"));
    assert_eq!((s[0].error_count, s[0].error_rate), (1, 0.25));
}

#[test]
fn python_float_sum_and_mean_are_compensated() {
    assert_eq!(py_sum(&[0.1; 10]), 1.0, "CPython 3.12 sum() is compensated");
    assert_eq!(py_sum(&[1e100, 1.0, -1e100]), 1.0);
    assert_eq!(mean(&[0.1, 0.2, 0.3]), 0.2);
    assert_eq!(mean(&[0.1, 0.2, 0.4]), 0.23333333333333334);
    assert_eq!(mean(&[-1.5, 0.5]), -0.5);
    assert_eq!(mean(&[0.0, 0.0]), 0.0);
}

// ---- prompt ----
#[test]
fn thousands_separators_match_python_format() {
    assert_eq!(commas_int(0), "0");
    assert_eq!(commas_int(999), "999");
    assert_eq!(commas_int(1234567), "1,234,567");
    assert_eq!(commas_int(-1234), "-1,234");
    assert_eq!(commas_float(1234567.5, 0), "1,234,568");
    assert_eq!(commas_float(2.5, 0), "2");
    assert_eq!(commas_float(0.4, 0), "0");
}

#[test]
fn workload_summary_limits_entries_and_orders_by_impact() {
    let snaps = vec![
        snap("low", "SELECT", 1.0),
        snap("high", "SELECT", 100.0),
        snap("mid", "SELECT", 10.0),
    ];
    let b = PromptBuilder {
        max_workload_entries: 2,
        ..Default::default()
    };
    let s = b.build_workload_summary(&snaps);
    assert!(s.contains("Total query patterns analyzed: 3") && s.contains("Showing top 2"));
    assert!(s.find("`high...`").unwrap() < s.find("`mid...`").unwrap());
    assert!(!s.contains("`low...`"));
    assert_eq!(b.build_workload_summary(&[]), "No workload data available.");
}

#[test]
fn eval_summary_reports_slo_status_and_violations() {
    let e = EvalResult::from_json(&json!({"eval_timestamp": "2026-01-01T00:00:00", "eval_type": "slo", "slo_passed": false, "slo_violations": {"p95_latency": {}}})).unwrap();
    let s = PromptBuilder::default().build_eval_summary(&[e]);
    assert!(s.contains("- SLO Status: FAILED") && s.contains("['p95_latency']"));
    assert_eq!(
        PromptBuilder::default().build_eval_summary(&[]),
        "No evaluation results available."
    );
}

#[test]
fn missing_schema_and_config_render_placeholders() {
    let b = PromptBuilder::default();
    assert!(b
        .build_schema_summary(None)
        .contains("(Schema information not provided)"));
    assert!(b
        .build_config_summary(None)
        .contains("(Configuration information not provided)"));
    let off = PromptBuilder {
        include_schema: false,
        ..Default::default()
    };
    assert!(off
        .build_schema_summary(Some(&json!({"tables": []})))
        .contains("not provided"));
}

#[test]
fn analysis_prompt_always_ends_with_the_json_only_instruction() {
    let p = PromptBuilder::default().build_analysis_prompt(
        &[],
        &[],
        None,
        None,
        &[],
        t("2026-01-01T00:00:00"),
    );
    assert!(
        p.starts_with("# Database Performance Analysis Request\n\nDate: 2026-01-01T00:00:00\n\n")
    );
    assert!(p.ends_with("Return ONLY the JSON object, no additional text."));
}

// ---- evaluators ----
#[test]
fn rag_metrics_on_hand_computed_cases() {
    let ds: Vec<Value> = vec![
        json!({"retrieved": ["a", "b"], "relevant": ["b"]}),
        json!({"retrieved": ["x", "y"], "relevant": ["z"]}),
    ];
    assert_eq!(calculate_mrr(&ds), 0.25);
    assert_eq!(calculate_precision_at_k(&ds, 2), 0.25);
    assert_eq!(calculate_recall_at_k(&ds, 2), 0.5);
    assert_eq!(calculate_mrr(&[]), 0.0);
}

#[test]
fn recall_ignores_queries_with_no_relevant_documents() {
    let ds = vec![
        json!({"retrieved": ["a"], "relevant": []}),
        json!({"retrieved": ["a"], "relevant": ["a"]}),
    ];
    assert_eq!(calculate_recall_at_k(&ds, 5), 1.0);
}

#[test]
fn missing_dataset_yields_the_error_dict_not_a_pass() {
    let dir = tempfile::tempdir().unwrap();
    let r = evaluate_rag(&load_dataset(&dir.path().join("nope.json")).unwrap());
    assert_eq!(r["error"], "No dataset available");
    assert_eq!(r["mrr"], 0.0);
}

#[test]
fn non_array_dataset_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("d.json"), "{\"a\": 1}").unwrap();
    assert!(load_dataset(&dir.path().join("d.json")).is_err());
}

#[test]
fn slo_thresholds_are_strict_inequalities() {
    let ok = SloMetrics {
        avg_p95_latency: 500.0,
        avg_p99_latency: 1000.0,
        avg_error_rate: 0.001,
        total_queries: 1,
        total_errors: 0,
    };
    assert_eq!(
        evaluate_slo(Some(&ok), &SloThresholds::default())["slo_passed"],
        true
    );
    let bad = SloMetrics {
        avg_p95_latency: 500.01,
        ..ok
    };
    let r = evaluate_slo(Some(&bad), &SloThresholds::default());
    assert_eq!(r["slo_passed"], false);
    assert!(
        r["violations"].get("p95_latency").is_some()
            && r["violations"].get("p99_latency").is_none()
    );
    assert_eq!(
        evaluate_slo(None, &SloThresholds::default())["slo_passed"],
        false
    );
}

// ---- stub architect ----
#[test]
fn stub_never_runs_explain_analyze_on_writes() {
    let r = generate_recommendation(
        &[snap("UPDATE t SET a = 1;", "UPDATE", 5.0)],
        "id",
        t("2026-01-01T00:00:00"),
    );
    assert_eq!(r["migration_sql"], "EXPLAIN UPDATE t SET a = 1;");
    let r = generate_recommendation(
        &[snap("SELECT 1;;", "select", 5.0)],
        "id",
        t("2026-01-01T00:00:00"),
    );
    assert_eq!(r["migration_sql"], "EXPLAIN (ANALYZE, BUFFERS) SELECT 1;");
}

#[test]
fn stub_picks_the_first_of_equal_impact_and_falls_back_without_snapshots() {
    let r = generate_recommendation(
        &[
            snap("SELECT 1", "SELECT", 5.0),
            snap("SELECT 2", "SELECT", 5.0),
        ],
        "id",
        t("2026-01-01T00:00:00"),
    );
    assert!(r["migration_sql"].as_str().unwrap().contains("SELECT 1"));
    let r = generate_recommendation(&[], "id", t("2026-01-01T00:00:00"));
    assert_eq!(
        (
            r["migration_sql"].as_str(),
            r["recommendation_type"].as_str()
        ),
        (Some("SELECT version();"), Some("config_tuning"))
    );
    assert_eq!(r["model_name"], "stub-architect");
}

#[test]
fn window_start_is_inclusive() {
    let mut logs = vec![
        log("2025-05-01T11:00:00", "SELECT 1", 1.0),
        log("2025-05-01T12:00:00", "SELECT 1", 1.0),
    ];
    let agg = WorkloadAggregator {
        min_query_count: 2,
        ..Default::default()
    };
    let s = agg.aggregate(&mut logs, t("2025-05-01T13:00:00"));
    assert_eq!(
        s[0].execution_count, 2,
        "a log exactly window_minutes before the newest is still inside the window"
    );
}

#[test]
fn pgss_delta_clamps_counters_that_went_down_and_drops_idle_rows() {
    use qwendba::pgss::{delta_rows, StatementRow};
    let mk = |calls, total, rows, hit, read| StatementRow {
        query: "q".into(),
        calls,
        total_exec_time_ms: total,
        rows,
        shared_blks_hit: hit,
        shared_blks_read: read,
        queryid: Some(1),
        ..Default::default()
    };
    let prev: std::collections::HashMap<_, _> = [mk(10, 10.0, 100, 50, 50)]
        .into_iter()
        .map(|r| (r.key(), r))
        .collect();
    let d = delta_rows(&[mk(12, 12.0, 90, 40, 40)], Some(&prev));
    assert_eq!(
        (
            d[0].calls,
            d[0].rows,
            d[0].shared_blks_hit,
            d[0].shared_blks_read
        ),
        (2, 0, 0, 0)
    );
    assert!(
        delta_rows(&[mk(10, 10.0, 100, 50, 50)], Some(&prev)).is_empty(),
        "no new calls"
    );
    let reset = delta_rows(&[mk(3, 3.0, 1, 1, 1)], Some(&prev));
    assert_eq!(
        reset[0].calls, 3,
        "counters went backwards: the row is taken as-is"
    );
}

#[test]
fn csv_lines_follow_python_csv_writer_quoting() {
    use qwendba::pgss::csv_line;
    let f = |v: &[&str]| csv_line(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert_eq!(f(&["a", "b c", ""]), "a,b c,\r\n");
    assert_eq!(
        f(&["x,y", "q\"r", "l1\nl2"]),
        "\"x,y\",\"q\"\"r\",\"l1\nl2\"\r\n"
    );
}

#[test]
fn review_mode_env_wins_over_config_and_defaults_on() {
    use qwendba::review::review_mode_from;
    assert!(review_mode_from(None, None));
    assert!(!review_mode_from(None, Some(false)));
    assert!(!review_mode_from(Some("off"), Some(true)));
    assert!(!review_mode_from(Some(" FALSE "), None));
    assert!(review_mode_from(Some("1"), Some(false)));
    assert!(review_mode_from(Some("  "), None), "blank env is ignored");
}
