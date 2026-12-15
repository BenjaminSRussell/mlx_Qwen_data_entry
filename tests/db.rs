//! Tests against a real PostgreSQL. Set `QWEN_DBA_TEST_DATABASE_URL` (e.g. `postgresql://qwen:qwen@localhost:5432/qwen_dba_test`);
//! without it the tests are skipped unless `QWENDBA_REQUIRE_DB=1` (CI), in which case they fail. Every test drops and
//! recreates the `qwen_dba` schema, so they run one at a time.
//!
//! `data_matches_the_python_sqlalchemy_layer` replays the sequence in `tests/golden/gen_golden_db.py` through the Rust code and
//! compares every table with what the original Python wrote.

use qwendba::db::{normalize_url, Db};
use qwendba::models::WorkloadSnapshot;
use qwendba::pgss::{StatSnapshotStore, StatementRow};
use qwendba::review::{ProposeArgs, ReviewQueue};
use qwendba::store;
use qwendba::ts::Ts;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(());

fn url() -> Option<String> {
    match std::env::var("QWEN_DBA_TEST_DATABASE_URL") {
        Ok(u) if !u.is_empty() => Some(u),
        _ => {
            assert!(
                std::env::var("QWENDBA_REQUIRE_DB").is_err(),
                "QWENDBA_REQUIRE_DB is set but QWEN_DBA_TEST_DATABASE_URL is not"
            );
            eprintln!("SKIPPED: QWEN_DBA_TEST_DATABASE_URL not set");
            None
        }
    }
}

/// Fresh schema + connection, holding the global lock.
fn fresh() -> Option<(std::sync::MutexGuard<'static, ()>, Db)> {
    let url = url()?;
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let db = Db::connect(&url).unwrap();
    db.batch("DROP SCHEMA IF EXISTS qwen_dba CASCADE").unwrap();
    db.init_schema().unwrap();
    Some((guard, db))
}

fn golden(f: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
        .join(f)
}

fn t(s: &str) -> Ts {
    Ts::from_iso(s).unwrap()
}

fn count(db: &Db, table: &str) -> i64 {
    db.query(&format!("SELECT COUNT(*) FROM qwen_dba.{table}"), &[])
        .unwrap()[0]
        .get(0)
}

// ------------------------------------------------------------------ plain behaviour

#[test]
fn url_normalisation_accepts_sqlalchemy_style() {
    assert_eq!(
        normalize_url("postgresql+psycopg2://a:b@h:1/d"),
        "postgresql://a:b@h:1/d"
    );
    assert_eq!(normalize_url("postgres://a@h/d"), "postgresql://a@h/d");
    assert_eq!(normalize_url("host=h user=u"), "host=h user=u");
}

#[test]
fn init_schema_is_idempotent_and_creates_tables_and_views() {
    let Some((_g, db)) = fresh() else { return };
    db.init_schema().unwrap();
    let names: Vec<String> = db
        .query(
            "SELECT table_name FROM information_schema.tables WHERE table_schema = 'qwen_dba'",
            &[],
        )
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    for n in [
        "workload_snapshots",
        "eval_results",
        "recommendations",
        "config_history",
        "stat_snapshots",
        "proposed_writes",
        "review_audit",
        "v_top_impact_queries",
        "v_recent_recommendations",
        "v_slo_compliance",
    ] {
        assert!(names.iter().any(|x| x == n), "missing {n}: {names:?}");
    }
}

#[test]
fn snapshots_round_trip_and_upsert_on_the_unique_key() {
    let Some((_g, db)) = fresh() else { return };
    let exp: Value =
        serde_json::from_str(&std::fs::read_to_string(golden("expected.json")).unwrap()).unwrap();
    let snaps: Vec<WorkloadSnapshot> = exp["aggregate"][1]["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| WorkloadSnapshot::from_json(v).unwrap())
        .collect();
    assert_eq!(store::save_snapshots(&db, &snaps), snaps.len());
    assert_eq!(
        store::save_snapshots(&db, &snaps),
        snaps.len(),
        "same key again is an upsert, not an error"
    );
    assert_eq!(count(&db, "workload_snapshots"), snaps.len() as i64);
    let back = store::load_recent_workload_snapshots(&db, 2).unwrap();
    assert_eq!(back.len(), 2);
    assert!(
        back[0].impact_score >= back[1].impact_score,
        "ordered by impact"
    );
    assert_eq!(back[0].query_fingerprint, snaps[0].query_fingerprint);
    assert_eq!(
        back[0].snapshot_timestamp, snaps[0].snapshot_timestamp,
        "microsecond timestamps survive the round trip"
    );
}

#[test]
fn failing_snapshot_is_skipped_not_fatal() {
    let Some((_g, db)) = fresh() else { return };
    let exp: Value =
        serde_json::from_str(&std::fs::read_to_string(golden("expected.json")).unwrap()).unwrap();
    let mut s = WorkloadSnapshot::from_json(&exp["aggregate"][1]["snapshots"][0]).unwrap();
    let ok = s.clone();
    s.error_rate = 123_456.0; // NUMERIC(5,4) overflow
    assert_eq!(store::save_snapshots(&db, &[s, ok]), 1);
}

#[test]
fn recommendation_and_eval_persistence_and_status_counts() {
    let Some((_g, db)) = fresh() else { return };
    let snaps = vec![];
    let rec = qwendba::stub::generate_recommendation(&snaps, "r-1", t("2026-01-01T00:00:00"));
    assert!(store::save_recommendation(&db, &rec));
    assert!(
        !store::save_recommendation(&db, &rec),
        "duplicate recommendation_id is refused, not fatal"
    );
    assert!(store::save_eval_result(
        &db,
        &json!({"eval_timestamp": "2026-01-01T00:00:00", "eval_type": "slo_check", "metrics": {}, "slo_passed": true})
    ));
    let counts = store::status_counts(&db).unwrap();
    assert_eq!(
        counts.iter().map(|c| c.1).collect::<Vec<_>>(),
        vec![0, 1, 1, 1]
    );
}

#[test]
fn empty_workload_slo_check_keeps_the_python_behaviour() {
    // the aggregate query always returns one row, so "no data" is all-zero metrics, which pass
    let Some((_g, db)) = fresh() else { return };
    let m = store::recent_workload_metrics(&db).unwrap().unwrap();
    assert_eq!((m.avg_p95_latency, m.total_queries), (0.0, 0));
    let r = qwendba::profiler::run_all_evaluations(
        &db,
        &qwendba::profiler::HarnessOptions {
            rag_dataset: None,
            slo: Default::default(),
            business_metric: None,
        },
        t("2026-01-01T00:00:00"),
    )
    .unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0]["slo_passed"], true);
    assert_eq!(count(&db, "eval_results"), 1);
}

#[test]
fn unmeasured_evaluations_do_not_write_scores() {
    let Some((_g, db)) = fresh() else { return };
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("not-present.json");
    let empty = temp.path().join("empty.json");
    std::fs::write(&empty, "[]").unwrap();
    for dataset in [&missing, &empty] {
        let results = qwendba::profiler::run_all_evaluations(
            &db,
            &qwendba::profiler::HarnessOptions {
                rag_dataset: Some(dataset),
                slo: Default::default(),
                business_metric: Some("search_relevance"),
            },
            t("2026-01-01T00:00:00"),
        )
        .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["eval_type"], "slo_check");
    }
    assert_eq!(count(&db, "eval_results"), 2);

    let measured = temp.path().join("measured.json");
    std::fs::write(
        &measured,
        r#"[{"retrieved":["wrong"],"relevant":["right"]}]"#,
    )
    .unwrap();
    let results = qwendba::profiler::run_all_evaluations(
        &db,
        &qwendba::profiler::HarnessOptions {
            rag_dataset: Some(&measured),
            slo: Default::default(),
            business_metric: None,
        },
        t("2026-01-01T00:00:00"),
    )
    .unwrap();
    assert_eq!(results[0]["overall_score"], 0.0);
    assert_eq!(results[0]["metrics"]["status"], "completed");
    assert_eq!(count(&db, "eval_results"), 4);
}

fn queue(db: Db, review_mode: bool) -> ReviewQueue {
    let url = url().unwrap();
    ReviewQueue {
        db,
        target: Some(Box::new(move |_| Db::connect(&url))),
        review_mode,
    }
}

#[test]
fn review_lifecycle_and_audit_trail() {
    let Some((_g, db)) = fresh() else { return };
    db.batch("DROP TABLE IF EXISTS qd_t; CREATE TABLE qd_t (a int)")
        .unwrap();
    let q = queue(Db::connect(&url().unwrap()).unwrap(), true);
    let p = q
        .propose("CREATE INDEX i ON qd_t (a)", "idx", &ProposeArgs::default())
        .unwrap();
    assert_eq!(
        (p.status.as_str(), p.parse_ok, p.source.as_str()),
        ("pending", true, "manual")
    );
    assert!(
        q.apply(&p.proposal_id, "x", true).is_err(),
        "not approved yet"
    );
    q.approve(&p.proposal_id, "alice", Some("ok")).unwrap();
    assert!(
        q.apply(&p.proposal_id, "x", false).is_err(),
        "no confirmation"
    );
    let done = q.apply(&p.proposal_id, "bob", true).unwrap();
    assert_eq!(
        (done.status.as_str(), done.applied_by.as_deref()),
        ("applied", Some("bob"))
    );
    let idx: i64 = db
        .query("SELECT COUNT(*) FROM pg_indexes WHERE indexname = 'i'", &[])
        .unwrap()[0]
        .get(0);
    assert_eq!(idx, 1, "the SQL really ran on the target");
    let actions: Vec<String> = q
        .audit_log(Some(&p.proposal_id), 50)
        .unwrap()
        .iter()
        .map(|a| a["action"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        actions,
        vec![
            "apply",
            "apply_blocked",
            "approve",
            "apply_blocked",
            "propose"
        ],
        "newest first"
    );
}

#[test]
fn unparseable_sql_is_queued_but_never_approved_or_applied() {
    let Some((_g, db)) = fresh() else { return };
    let q = queue(db, false);
    let p = q
        .propose("SELEC 1", "typo", &ProposeArgs::default())
        .unwrap();
    assert!(!p.parse_ok && p.parse_error.is_some());
    assert!(q
        .approve(&p.proposal_id, "a", None)
        .unwrap_err()
        .to_string()
        .contains("does not parse"));
    assert!(q
        .apply(&p.proposal_id, "a", true)
        .unwrap_err()
        .to_string()
        .contains("SQL does not parse"));
}

#[test]
fn destructive_sql_is_flagged_and_reject_needs_a_reason() {
    let Some((_g, db)) = fresh() else { return };
    let q = queue(db, true);
    let p = q
        .propose(
            "DROP TABLE x; DELETE FROM y",
            "danger",
            &ProposeArgs::default(),
        )
        .unwrap();
    assert_eq!(
        p.destructive,
        vec!["DROP TABLE", "DELETE without WHERE (deletes every row)"]
    );
    assert!(q.reject(&p.proposal_id, "a", "  ").is_err());
    let r = q.reject(&p.proposal_id, "a", " no ").unwrap();
    assert_eq!(
        (r.status.as_str(), r.reason.as_deref()),
        ("rejected", Some("no"))
    );
    assert!(
        q.approve(&p.proposal_id, "a", None).is_err(),
        "rejected is final"
    );
}

#[test]
fn failed_apply_rolls_back_and_is_recorded() {
    let Some((_g, db)) = fresh() else { return };
    db.batch("DROP TABLE IF EXISTS qd_r; CREATE TABLE qd_r (a int)")
        .unwrap();
    let q = queue(db, false);
    let p = q
        .propose(
            "INSERT INTO qd_r VALUES (1); INSERT INTO qd_missing VALUES (1)",
            "half",
            &ProposeArgs::default(),
        )
        .unwrap();
    let err = q.apply(&p.proposal_id, "a", true).unwrap_err().to_string();
    assert!(err.starts_with("apply failed (rolled back)"), "{err}");
    let n: i64 = Db::connect(&url().unwrap())
        .unwrap()
        .query("SELECT COUNT(*) FROM qd_r", &[])
        .unwrap()[0]
        .get(0);
    assert_eq!(n, 0, "the first statement was rolled back with the second");
    let after = q.get(&p.proposal_id).unwrap();
    assert_eq!(after.status, "failed");
    assert!(after.apply_error.unwrap().contains("qd_missing"));
}

#[test]
fn list_filters_by_status_newest_first() {
    let Some((_g, db)) = fresh() else { return };
    let q = queue(db, true);
    for n in ["one", "two", "three"] {
        q.propose("SELECT 1", n, &ProposeArgs::default()).unwrap();
    }
    let all: Vec<String> = q
        .list(None, 10)
        .unwrap()
        .into_iter()
        .map(|p| p.title)
        .collect();
    assert_eq!(all, vec!["three", "two", "one"]);
    assert_eq!(q.list(Some("approved"), 10).unwrap().len(), 0);
    assert_eq!(q.list(None, 2).unwrap().len(), 2);
}

#[test]
fn stat_history_save_load_prune_and_csv_export() {
    let Some((_g, db)) = fresh() else { return };
    let st = StatSnapshotStore::new(&db);
    let row = |q: &str, id: Option<i64>| StatementRow {
        query: q.into(),
        calls: 10,
        total_exec_time_ms: 5.0,
        queryid: id,
        dbid: Some(1),
        userid: Some(2),
        ..Default::default()
    };
    let rows = [row("SELECT 1", Some(7)), row("SELECT 2", None)];
    assert_eq!(st.save(&rows, t("2026-01-01T00:00:00")).unwrap(), 2);
    assert_eq!(st.save(&rows[..1], t("2026-01-03T00:00:00")).unwrap(), 1);
    assert_eq!(
        st.latest_capture(None).unwrap(),
        Some(t("2026-01-03T00:00:00"))
    );
    assert_eq!(
        st.latest_capture(Some(t("2026-01-01T00:00:00"))).unwrap(),
        None
    );
    assert_eq!(st.load_capture(t("2026-01-01T00:00:00")).unwrap().len(), 2);
    assert_eq!(
        st.prune(Some(0.0), None, None).unwrap(),
        0,
        "no retention means no pruning"
    );
    assert_eq!(
        st.prune(None, Some(t("2026-01-02T00:00:00")), None)
            .unwrap(),
        2
    );
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("nested").join("s.csv");
    assert_eq!(st.export_csv(&out, None, None).unwrap(), 1);
    assert!(std::fs::read_to_string(out)
        .unwrap()
        .starts_with("captured_at,queryid,dbid"));
}

#[test]
fn pg_stat_statements_source_reads_the_live_view() {
    let Some((_g, db)) = fresh() else { return };
    if db
        .batch("CREATE EXTENSION IF NOT EXISTS pg_stat_statements")
        .is_err()
        || db
            .query("SELECT 1 FROM pg_stat_statements LIMIT 1", &[])
            .is_err()
    {
        assert!(
            std::env::var("QWENDBA_REQUIRE_PGSS").is_err(),
            "pg_stat_statements is not preloaded"
        );
        eprintln!("SKIPPED: pg_stat_statements not preloaded");
        return;
    }
    db.batch("SELECT pg_stat_statements_reset()").unwrap();
    for i in 0..5 {
        db.query("SELECT $1::int + 1 AS pgss_probe_marker", &[&i])
            .unwrap();
    }
    db.batch("BEGIN; COMMIT; SET work_mem = '8MB'").unwrap();
    let src = qwendba::pgss::PgStatStatementsSource::new(&db, 1, true);
    let rows = src.fetch().unwrap();
    let probe = rows
        .iter()
        .find(|r| r.query.contains("pgss_probe_marker"))
        .expect("probe statement captured");
    assert_eq!(probe.calls, 5);
    assert!(
        rows.iter()
            .all(|r| !r.query.to_uppercase().starts_with("BEGIN")
                && !r.query.to_uppercase().starts_with("COMMIT")
                && !r.query.to_uppercase().starts_with("SET ")),
        "utility statements are filtered: {:?}",
        rows.iter().map(|r| &r.query).collect::<Vec<_>>()
    );
    let now = t("2030-01-01T00:00:00");
    let (snaps, pending) =
        qwendba::profiler::snapshots_from_pg_stat_statements(&db, &db, &Default::default(), now)
            .unwrap();
    assert!(snaps.iter().any(|s| s
        .example_query
        .as_deref()
        .is_some_and(|q| q.contains("pgss_probe_marker"))));
    let (saved, _) =
        qwendba::profiler::commit_pending_capture(&db, &db, &Default::default(), pending).unwrap();
    assert!(saved > 0);
    assert_eq!(count(&db, "stat_snapshots"), saved as i64);
}

// ------------------------------------------------------------------ data parity with the Python

fn jtext(db: &Db, table: &str) -> Value {
    let rows = db.query(&format!("SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY t.id), '[]'::jsonb)::text FROM qwen_dba.{table} t"), &[]).unwrap();
    serde_json::from_str(&rows[0].get::<_, String>(0)).unwrap()
}

/// Strip what legitimately differs between runs (clock values, random proposal ids, driver error prefixes).
fn normalise(mut v: Value, ids: &[String]) -> Value {
    fn walk(v: &mut Value) {
        match v {
            Value::Object(m) => {
                for k in [
                    "created_at",
                    "updated_at",
                    "reviewed_at",
                    "applied_at",
                    "ts",
                ] {
                    if let Some(x) = m.get_mut(k) {
                        *x = json!(!x.is_null());
                    }
                }
                for (_, x) in m.iter_mut() {
                    walk(x);
                }
            }
            Value::Array(a) => a.iter_mut().for_each(walk),
            Value::String(s) => {
                // pglast appends ", at index N" to parse errors; the Rust binding does not expose the position
                if let Some((head, _)) = s.split_once(", at index ") {
                    *s = head.to_string();
                }
                if let Some(rest) = s.strip_prefix("(psycopg2.errors.") {
                    if let Some((_, msg)) = rest.split_once(") ") {
                        *s = msg.to_string();
                    }
                }
            }
            _ => {}
        }
    }
    walk(&mut v);
    let mut text = serde_json::to_string(&v).unwrap();
    for (i, id) in ids.iter().enumerate() {
        text = text.replace(id.as_str(), &format!("P{}", i + 1));
    }
    serde_json::from_str(&text).unwrap()
}

fn proposal_ids(tables: &Value) -> Vec<String> {
    tables["proposed_writes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["proposal_id"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn data_matches_the_python_sqlalchemy_layer() {
    let Some((_g, db)) = fresh() else { return };
    let url = url().unwrap();
    db.batch("DROP TABLE IF EXISTS qd_scratch").unwrap();
    db.batch("CREATE TABLE qd_scratch (id int, name text)")
        .unwrap();
    let exp: Value =
        serde_json::from_str(&std::fs::read_to_string(golden("expected.json")).unwrap()).unwrap();
    let mut log: Vec<Value> = vec![];
    let mut push = |k: &str, v: Value| log.push(json!([k, v]));

    // snapshots
    let snaps: Vec<WorkloadSnapshot> = exp["aggregate"][1]["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| WorkloadSnapshot::from_json(v).unwrap())
        .collect();
    push("save_snapshots", json!(store::save_snapshots(&db, &snaps)));
    let mut bumped = snaps[0].clone();
    bumped.execution_count = 999;
    bumped.avg_execution_time_ms = 12.345;
    bumped.p95_latency_ms = Some(77.7);
    bumped.impact_score = 5555.5;
    push(
        "save_snapshots_upsert",
        json!(store::save_snapshots(&db, &[bumped])),
    );
    let loaded = store::load_recent_workload_snapshots(&db, 3).unwrap();
    push(
        "load_recent",
        Value::Array(loaded.iter().map(WorkloadSnapshot::to_json).collect()),
    );

    // recommendations
    let recs: Vec<Value> = (0..3)
        .map(|i| {
            let mut r = exp["stub"][i]["recommendation"].clone();
            r["recommendation_id"] = json!(format!("rec-{i}"));
            r
        })
        .collect();
    push(
        "save_recommendation",
        json!(recs
            .iter()
            .map(|r| store::save_recommendation(&db, r))
            .collect::<Vec<_>>()),
    );
    push(
        "save_recommendation_duplicate",
        json!(store::save_recommendation(&db, &recs[0])),
    );

    // evaluations
    let fixed = "2026-03-04T05:06:07.890123";
    let evals = [
        json!({"eval_timestamp": fixed, "eval_type": "rag_accuracy", "metrics": {"mrr": 0.5, "test_count": 3}, "rag_mrr": 0.5,
               "rag_precision_at_k": 0.25, "rag_recall_at_k": 0.75, "test_count": 3, "overall_score": 0.5}),
        json!({"eval_timestamp": fixed, "eval_type": "slo_check", "metrics": {"slo_passed": false}, "p95_latency_ms": 600.123456,
               "p99_latency_ms": 1200.5, "error_rate": 0.0123, "slo_passed": false,
               "slo_violations": {"p95_latency": {"actual": 600.123456, "threshold": 500}}}),
        json!({"eval_timestamp": fixed, "eval_type": "business_metrics", "metrics": {"score": 0.85}, "overall_score": 0.85}),
    ];
    push(
        "save_eval",
        json!(evals
            .iter()
            .map(|e| store::save_eval_result(&db, e))
            .collect::<Vec<_>>()),
    );

    // review queue
    let target = {
        let url = url.clone();
        move || -> qwendba::review::TargetFactory {
            let url = url.clone();
            Box::new(move |_| Db::connect(&url))
        }
    };
    let q = ReviewQueue {
        db: Db::connect(&url).unwrap(),
        target: Some(target()),
        review_mode: true,
    };
    let p1 = q
        .propose(
            "CREATE INDEX idx_qd_name ON qd_scratch (name)",
            "index name",
            &ProposeArgs {
                confidence: Some(0.9),
                source: Some("architect"),
                recommendation_id: Some("rec-0"),
                ..Default::default()
            },
        )
        .unwrap();
    let p2 = q
        .propose(
            "DROP TABLE qd_scratch",
            "drop it",
            &ProposeArgs {
                current_sql: Some("CREATE TABLE qd_scratch (id int)"),
                actor: Some("bob"),
                ..Default::default()
            },
        )
        .unwrap();
    let p3 = q
        .propose("SELEC 1", "typo", &ProposeArgs::default())
        .unwrap();
    let p4 = q
        .propose(
            "SELECT * FROM qd_does_not_exist",
            "will fail at run time",
            &ProposeArgs::default(),
        )
        .unwrap();
    let p5 = q
        .propose(
            "DELETE FROM qd_scratch",
            "wipe",
            &ProposeArgs {
                confidence: Some(0.123456),
                ..Default::default()
            },
        )
        .unwrap();
    let outcome = |r: anyhow::Result<qwendba::review::Proposal>, unparseable_label: bool| match r {
        Ok(p) => format!("ok:{}", p.status),
        Err(e) if unparseable_label => {
            format!("refused:{}", e.to_string().split(" (").next().unwrap())
        }
        Err(_) => "refused".to_string(),
    };
    let mut step = |label: &str, r: anyhow::Result<qwendba::review::Proposal>| {
        push(label, json!(outcome(r, label == "approve_unparseable")))
    };
    step(
        "apply_before_approval",
        q.apply(&p1.proposal_id, "carol", true),
    );
    step(
        "approve_1",
        q.approve(&p1.proposal_id, "alice", Some("looks fine")),
    );
    step(
        "apply_without_confirm",
        q.apply(&p1.proposal_id, "carol", false),
    );
    step("apply_1", q.apply(&p1.proposal_id, "carol", true));
    step("apply_1_again", q.apply(&p1.proposal_id, "carol", true));
    step(
        "approve_unparseable",
        q.approve(&p3.proposal_id, "alice", None),
    );
    step(
        "reject_without_reason",
        q.reject(&p2.proposal_id, "alice", "  "),
    );
    step(
        "reject_2",
        q.reject(&p2.proposal_id, "alice", "  too risky  "),
    );
    step(
        "approve_rejected",
        q.approve(&p2.proposal_id, "alice", None),
    );
    step("approve_4", q.approve(&p4.proposal_id, "alice", None));
    step("apply_4_fails", q.apply(&p4.proposal_id, "carol", true));
    step("approve_5_no_actor", q.approve(&p5.proposal_id, "", None));
    // REVIEW_MODE=1 is set in the environment of the Python run and wins over the config value there
    let q_off = ReviewQueue {
        db: Db::connect(&url).unwrap(),
        target: Some(target()),
        review_mode: true,
    };
    step(
        "apply_5_review_off",
        q_off.apply(&p5.proposal_id, "dave", true),
    );
    let titles = |l: Vec<qwendba::review::Proposal>| {
        json!(l.into_iter().map(|p| p.title).collect::<Vec<_>>())
    };
    push("list_pending", titles(q.list(Some("pending"), 50).unwrap()));
    push("list_all", titles(q.list(None, 50).unwrap()));

    // stat history
    let r = |q: &str, calls, tot, mean, sd, mn, mx, rows, hit, rd, id: Option<i64>, user| {
        StatementRow {
            query: q.into(),
            calls,
            total_exec_time_ms: tot,
            mean_exec_time_ms: mean,
            stddev_exec_time_ms: sd,
            min_exec_time_ms: mn,
            max_exec_time_ms: mx,
            rows,
            shared_blks_hit: hit,
            shared_blks_read: rd,
            queryid: id,
            dbid: Some(5),
            userid: Some(user),
        }
    };
    let rows = [
        r(
            "SELECT * FROM users WHERE id = $1",
            100,
            250.5,
            2.505,
            1.25,
            0.5,
            20.0,
            100,
            900,
            100,
            Some(11),
            10,
        ),
        r(
            "INSERT INTO log (m) VALUES ($1), (',\"quoted\"')",
            1000,
            50.0,
            0.05,
            0.01,
            0.01,
            0.5,
            1000,
            0,
            0,
            None,
            11,
        ),
        r(
            "select\n  1",
            1,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            1,
            0,
            0,
            Some(15),
            10,
        ),
    ];
    let st = StatSnapshotStore::new(&db);
    let (t1, t2, t3) = (
        t("2026-01-01T00:00:00"),
        t("2026-01-02T12:30:15.250000"),
        t("2026-01-10T00:00:00"),
    );
    push(
        "stat_save",
        json!([
            st.save(&rows, t1).unwrap(),
            st.save(&rows[..2], t2).unwrap(),
            st.save(&rows[..1], t3).unwrap()
        ]),
    );
    push(
        "captures",
        json!(st
            .captures(10)
            .unwrap()
            .iter()
            .map(|c| json!([c.0.iso(), c.1, c.2]))
            .collect::<Vec<_>>()),
    );
    let s = |o: Option<Ts>| o.map_or("None".to_string(), Ts::py_str);
    push(
        "latest",
        json!([
            s(st.latest_capture(None).unwrap()),
            s(st.latest_capture(Some(t3)).unwrap()),
            s(st.latest_capture(Some(t1)).unwrap())
        ]),
    );
    let mut cap: Vec<(Vec<String>, i64, f64)> = st
        .load_capture(t1)
        .unwrap()
        .into_iter()
        .map(|(k, v)| {
            let o = |x: Option<i64>| x.map_or("None".to_string(), |v| v.to_string());
            let key = match k {
                qwendba::pgss::RowKey::Id(q, d, u) => vec![q.to_string(), o(d), o(u)],
                qwendba::pgss::RowKey::Text(q, d, u) => vec!["q".to_string(), q, o(d), o(u)],
            };
            (key, v.calls, v.total_exec_time_ms)
        })
        .collect();
    cap.sort_by(|a, b| a.0.cmp(&b.0));
    push(
        "load_capture",
        json!(cap
            .iter()
            .map(|c| json!([c.0, c.1, c.2]))
            .collect::<Vec<_>>()),
    );
    let dir = tempfile::tempdir().unwrap();
    push(
        "export_all",
        json!(st
            .export_csv(&dir.path().join("all.csv"), None, None)
            .unwrap()),
    );
    push(
        "export_range",
        json!(st
            .export_csv(&dir.path().join("range.csv"), Some(t2), Some(t3))
            .unwrap()),
    );
    push(
        "prune_by_days",
        json!(st
            .prune(Some(5.0), None, Some(t("2026-01-11T00:00:00")))
            .unwrap()),
    );
    push("prune_none", json!(st.prune(None, None, None).unwrap()));
    push(
        "prune_before",
        json!(st.prune(None, Some(t2), None).unwrap()),
    );

    // compare
    let want: Value =
        serde_json::from_str(&std::fs::read_to_string(golden("db_expected.json")).unwrap())
            .unwrap();
    let want_ids = proposal_ids(&want["tables"]);
    let tables: Value = Value::Object(
        [
            "workload_snapshots",
            "recommendations",
            "eval_results",
            "proposed_writes",
            "review_audit",
            "stat_snapshots",
        ]
        .iter()
        .map(|n| (n.to_string(), jtext(&db, n)))
        .collect(),
    );
    let got_ids = proposal_ids(&tables);
    // golden log entries hold model_dump_json strings for load_recent
    let mut want_log = want["log"].clone();
    for e in want_log.as_array_mut().unwrap() {
        if e[0] == "load_recent" {
            e[1] = Value::Array(
                e[1].as_array()
                    .unwrap()
                    .iter()
                    .map(|s| serde_json::from_str(s.as_str().unwrap()).unwrap())
                    .collect(),
            );
        }
    }
    assert_eq!(got_ids.len(), 5);
    let (g, w) = (
        normalise(json!({"log": log, "tables": tables}), &got_ids),
        normalise(
            json!({"log": want_log, "tables": want["tables"].clone()}),
            &want_ids,
        ),
    );
    for (name, gv) in g["tables"].as_object().unwrap() {
        assert_eq!(
            gv, &w["tables"][name],
            "table {name} differs from the Python-written data"
        );
    }
    let (gl, wl) = (g["log"].as_array().unwrap(), w["log"].as_array().unwrap());
    assert_eq!(gl.len(), wl.len());
    for (a, b) in gl.iter().zip(wl) {
        assert_eq!(a, b, "log entry {}", a[0]);
    }
    for (f, name) in [
        ("all.csv", "stats_export.csv"),
        ("range.csv", "stats_export_range.csv"),
    ] {
        assert_eq!(
            std::fs::read(dir.path().join(f)).unwrap(),
            std::fs::read(golden(name)).unwrap(),
            "csv {name}"
        );
    }
}

/// A second reviewer's apply, or reject, of the same proposal while the first apply is between its
/// check and its write. The race is staged from inside the target factory, which runs after the
/// first apply has checked the proposal. Before the claim existed, the nested apply ran the write too.
#[test]
fn concurrent_apply_of_the_same_proposal_writes_once() {
    let Some((_g, db)) = fresh() else { return };
    db.batch("DROP TABLE IF EXISTS qd_race; CREATE TABLE qd_race (a int)")
        .unwrap();
    let q = queue(db, true);
    let p = q
        .propose(
            "INSERT INTO qd_race VALUES (1)",
            "race",
            &ProposeArgs::default(),
        )
        .unwrap();
    q.approve(&p.proposal_id, "ben", None).unwrap();
    let url = url().unwrap();
    let pid = p.proposal_id.clone();
    let raced = std::cell::Cell::new(false);
    let url_for_factory = url.clone();
    let q_target = ReviewQueue {
        db: Db::connect(&url).unwrap(),
        target: Some(Box::new(move |_| {
            if !raced.replace(true) {
                let second = ReviewQueue {
                    db: Db::connect(&url_for_factory).unwrap(),
                    target: Some(Box::new({
                        let u = url_for_factory.clone();
                        move |_| Db::connect(&u)
                    })),
                    review_mode: true,
                };
                let err = second.apply(&pid, "other", true);
                assert!(
                    err.is_err(),
                    "a second apply of an approved proposal must be refused"
                );
            }
            Db::connect(&url_for_factory)
        })),
        review_mode: true,
    };
    let applied = q_target.apply(&p.proposal_id, "ben", true).unwrap();
    assert_eq!(applied.status, "applied");
    assert_eq!(applied.applied_by.as_deref(), Some("ben"));
    assert_eq!(
        Db::connect(&url)
            .unwrap()
            .query("SELECT COUNT(*) FROM qd_race", &[])
            .unwrap()[0]
            .get::<_, i64>(0),
        1,
        "the write ran once"
    );
}

#[test]
fn reject_cannot_overwrite_an_apply_in_progress() {
    let Some((_g, db)) = fresh() else { return };
    db.batch("DROP TABLE IF EXISTS qd_race2; CREATE TABLE qd_race2 (a int)")
        .unwrap();
    let url = url().unwrap();
    let p = queue(db, true)
        .propose(
            "INSERT INTO qd_race2 VALUES (2)",
            "race2",
            &ProposeArgs::default(),
        )
        .unwrap();
    let q_setup = queue(Db::connect(&url).unwrap(), true);
    q_setup.approve(&p.proposal_id, "ben", None).unwrap();
    let raced = std::cell::Cell::new(false);
    let pid = p.proposal_id.clone();
    let url_for_factory = url.clone();
    let q_target = ReviewQueue {
        db: Db::connect(&url).unwrap(),
        target: Some(Box::new(move |_| {
            if !raced.replace(true) {
                let rejecter = ReviewQueue {
                    db: Db::connect(&url_for_factory).unwrap(),
                    target: None,
                    review_mode: true,
                };
                let err = rejecter.reject(&pid, "other", "changed my mind");
                assert!(
                    err.is_err(),
                    "reject must not overwrite an apply in progress"
                );
            }
            Db::connect(&url_for_factory)
        })),
        review_mode: true,
    };
    let applied = q_target.apply(&p.proposal_id, "ben", true).unwrap();
    assert_eq!(applied.status, "applied");
    assert_eq!(
        Db::connect(&url)
            .unwrap()
            .query("SELECT COUNT(*) FROM qd_race2", &[])
            .unwrap()[0]
            .get::<_, i64>(0),
        1
    );
}
