//! End-to-end tests of the real `qwendba` binary.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_qwendba"))
}
fn golden(f: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
        .join(f)
}
fn ok(o: &Output) -> String {
    assert!(
        o.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout.clone()).unwrap()
}

fn profile(dir: &Path) -> PathBuf {
    let out = bin()
        .args(["profile", "--log"])
        .arg(golden("workload.jsonl"))
        .args([
            "--source-type",
            "application_logs",
            "--log-format",
            "json",
            "--min-query-count",
            "1",
            "--now",
            "2026-03-04T05:06:07",
        ])
        .output()
        .unwrap();
    let p = dir.join("snaps.json");
    std::fs::write(&p, ok(&out)).unwrap();
    p
}

#[test]
fn fingerprint_prints_all_facets() {
    let v: Value = serde_json::from_str(&ok(&bin()
        .args(["fingerprint", "SELECT * FROM users WHERE id = 3"])
        .output()
        .unwrap()))
    .unwrap();
    assert_eq!(v["type"], "SELECT");
    assert_eq!(v["tables"][0], "users");
    assert_eq!(v["hash"].as_str().unwrap().len(), 16);
}

#[test]
fn profile_then_prompt_then_recommend_pipeline() {
    let dir = tempfile::tempdir().unwrap();
    let snaps = profile(dir.path());
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&snaps).unwrap()).unwrap();
    assert!(v.as_array().unwrap().len() >= 4);
    let prompt = ok(&bin()
        .args(["prompt", "--snapshots"])
        .arg(&snaps)
        .args(["--date", "2026-01-01T00:00:00", "--focus", "indexes"])
        .output()
        .unwrap());
    assert!(
        prompt.contains("Date: 2026-01-01T00:00:00")
            && prompt.contains("## Focus Areas\n\n- indexes\n")
    );
    let rec: Value = serde_json::from_str(&ok(&bin()
        .args(["recommend", "--snapshots"])
        .arg(&snaps)
        .args(["--id", "abc"])
        .output()
        .unwrap()))
    .unwrap();
    assert_eq!(rec["recommendation_id"], "abc");
    assert!(rec["migration_sql"]
        .as_str()
        .unwrap()
        .starts_with("EXPLAIN"));
}

#[test]
fn recommend_without_snapshots_is_the_health_check() {
    let rec: Value = serde_json::from_str(&ok(&bin().arg("recommend").output().unwrap())).unwrap();
    assert_eq!(rec["migration_sql"], "SELECT version();");
}

#[test]
fn recommend_from_model_response_prints_what_python_writes() {
    let g: Value =
        serde_json::from_str(&std::fs::read_to_string(golden("architect_expected.json")).unwrap())
            .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let reply = dir.path().join("reply.txt");
    for i in [0, 2, 3] {
        let case = &g["cases"][i];
        std::fs::write(&reply, case["response"].as_str().unwrap()).unwrap();
        let out = ok(&bin()
            .arg("recommend")
            .arg("--model-response")
            .arg(&reply)
            .args(["--now", g["fixed_now"].as_str().unwrap()])
            .output()
            .unwrap());
        assert_eq!(
            out,
            format!("{}\n", case["create"]["ok"].as_str().unwrap()),
            "case {i}"
        );
    }
    // a reply without a usable object (or one pydantic rejects) fails with exit code 1
    for bad in ["no json here", "{}", "{\"title\": 5}"] {
        std::fs::write(&reply, bad).unwrap();
        let o = bin()
            .arg("recommend")
            .arg("--model-response")
            .arg(&reply)
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(1), "{bad}");
    }
}

#[test]
fn eval_rag_reports_metrics_for_the_example_dataset() {
    let ds = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("sample_rag_dataset.json");
    let v: Value = serde_json::from_str(&ok(&bin()
        .args(["eval-rag", "--dataset"])
        .arg(ds)
        .output()
        .unwrap()))
    .unwrap();
    assert_eq!(v["test_count"], 3);
    assert!(v["mrr"].as_f64().unwrap() > 0.0);
}

#[test]
fn eval_slo_exit_code_reflects_compliance() {
    let pass = bin()
        .args(["eval-slo", "--avg-p95", "100", "--avg-p99", "200"])
        .output()
        .unwrap();
    assert_eq!(pass.status.code(), Some(0));
    let fail = bin()
        .args(["eval-slo", "--avg-p95", "900", "--avg-p99", "200"])
        .output()
        .unwrap();
    assert_eq!(fail.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&fail.stdout).contains("p95_latency"));
}

#[test]
fn missing_files_and_bad_input_exit_2() {
    for args in [
        vec!["profile", "--log", "does-not-exist.log"],
        vec!["prompt", "--snapshots", "does-not-exist.json"],
        vec!["profile", "--log", "x", "--source-type", "bogus"],
    ] {
        let o = bin().args(&args).output().unwrap();
        assert_eq!(o.status.code(), Some(2), "{args:?}");
        assert!(String::from_utf8_lossy(&o.stderr).contains("error:"));
    }
}

#[test]
fn postgres_text_profile_reads_the_example_log() {
    let log = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("sample_postgres_log.txt");
    let o = bin()
        .args(["profile", "--min-query-count", "1", "--log"])
        .arg(log)
        .output()
        .unwrap();
    let v: Value = serde_json::from_str(&ok(&o)).unwrap();
    assert!(v.is_array());
}

#[test]
fn prompt_system_flag_prints_the_system_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let s = profile(dir.path());
    let out = ok(&bin()
        .args(["prompt", "--system", "--snapshots"])
        .arg(s)
        .output()
        .unwrap());
    assert!(out.starts_with("You are an expert Database Administrator AI assistant"));
}

// ---------------------------------------------------------------- with a real PostgreSQL

static DB_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn db_url() -> Option<String> {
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

fn dbbin(url: &str) -> Command {
    let mut c = bin();
    c.env("QWEN_DBA_DATABASE_URL", url)
        .env_remove("QWEN_DBA_PRIMARY_URL")
        .env_remove("REVIEW_MODE");
    c
}

fn fresh_db() -> Option<(std::sync::MutexGuard<'static, ()>, String)> {
    let url = db_url()?;
    let g = DB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let db = qwendba::db::Db::connect(&url).unwrap();
    db.batch("DROP SCHEMA IF EXISTS qwen_dba CASCADE").unwrap();
    Some((g, url))
}

fn count(url: &str, table: &str) -> i64 {
    qwendba::db::Db::connect(url)
        .unwrap()
        .query(&format!("SELECT COUNT(*) FROM qwen_dba.{table}"), &[])
        .unwrap()[0]
        .get(0)
}

#[test]
fn db_pipeline_init_profile_eval_recommend_status() {
    let Some((_g, url)) = fresh_db() else { return };
    ok(&dbbin(&url).arg("init-db").output().unwrap());
    ok(&dbbin(&url).arg("init-db").output().unwrap()); // idempotent
    let log = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("sample_postgres_log.txt");
    let o = dbbin(&url)
        .args([
            "profile",
            "--save",
            "--min-query-count",
            "1",
            "--window-minutes",
            "10000000",
            "--log",
        ])
        .arg(&log)
        .output()
        .unwrap();
    ok(&o);
    assert!(count(&url, "workload_snapshots") >= 1);
    let ds = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("sample_rag_dataset.json");
    let ev: Value = serde_json::from_str(&ok(&dbbin(&url)
        .args(["eval", "--rag-dataset"])
        .arg(&ds)
        .output()
        .unwrap()))
    .unwrap();
    assert_eq!(ev.as_array().unwrap().len(), 2);
    assert_eq!(count(&url, "eval_results"), 2);
    let rec: Value = serde_json::from_str(&ok(&dbbin(&url)
        .args(["recommend", "--db"])
        .output()
        .unwrap()))
    .unwrap();
    assert!(
        rec["migration_sql"]
            .as_str()
            .unwrap()
            .starts_with("EXPLAIN"),
        "built from the stored snapshots, not the health check"
    );
    assert_eq!(count(&url, "recommendations"), 1);
    let status = ok(&dbbin(&url).arg("status").output().unwrap());
    assert!(
        status.contains("Recommendations: 1") && status.contains("Pending Recommendations: 1"),
        "{status}"
    );
}

#[test]
fn db_commands_without_a_url_exit_2_with_a_hint() {
    let o = bin()
        .env_remove("QWEN_DBA_DATABASE_URL")
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("--database-url"));
}

#[test]
fn review_cli_requires_approval_and_confirmation() {
    let Some((_g, url)) = fresh_db() else { return };
    ok(&dbbin(&url).arg("init-db").output().unwrap());
    qwendba::db::Db::connect(&url)
        .unwrap()
        .batch("DROP TABLE IF EXISTS cli_t; CREATE TABLE cli_t (a int)")
        .unwrap();
    let out = ok(&dbbin(&url)
        .args([
            "review",
            "propose",
            "--title",
            "idx",
            "--sql",
            "CREATE INDEX cli_i ON cli_t (a)",
        ])
        .output()
        .unwrap());
    let id = out.split_whitespace().next().unwrap().to_string();
    assert!(id.starts_with("pw-") && out.contains("[pending]") && out.contains("+++ proposed"));
    let blocked = dbbin(&url)
        .args(["review", "apply", &id, "--by", "me", "--confirm"])
        .output()
        .unwrap();
    assert_eq!(blocked.status.code(), Some(1), "not approved: refused");
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("not approved"));
    ok(&dbbin(&url)
        .args(["review", "approve", &id, "--by", "alice"])
        .output()
        .unwrap());
    let unconfirmed = dbbin(&url)
        .args(["review", "apply", &id, "--by", "me"])
        .output()
        .unwrap();
    assert_eq!(unconfirmed.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&unconfirmed.stderr).contains("--confirm"));
    let applied = ok(&dbbin(&url)
        .args(["review", "apply", &id, "--by", "me", "--confirm"])
        .output()
        .unwrap());
    assert!(applied.contains("[applied]"));
    let audit: Value = serde_json::from_str(&ok(&dbbin(&url)
        .args(["review", "audit", &id])
        .output()
        .unwrap()))
    .unwrap();
    assert_eq!(
        audit
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["action"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["apply", "approve", "apply_blocked", "propose"]
    );
    let list = ok(&dbbin(&url)
        .args(["review", "list", "--status", "applied"])
        .output()
        .unwrap());
    assert!(list.contains(&id));
}

#[test]
fn review_cli_rejects_unparseable_sql_and_needs_a_reason() {
    let Some((_g, url)) = fresh_db() else { return };
    ok(&dbbin(&url).arg("init-db").output().unwrap());
    let out = ok(&dbbin(&url)
        .args(["review", "propose", "--title", "typo", "--sql", "SELEC 1"])
        .output()
        .unwrap());
    let id = out.split_whitespace().next().unwrap().to_string();
    assert!(out.contains("does not parse"));
    assert_eq!(
        dbbin(&url)
            .args(["review", "approve", &id, "--by", "a"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(1)
    );
    assert_eq!(
        dbbin(&url)
            .args(["review", "reject", &id, "--by", "a", "--reason", " "])
            .output()
            .unwrap()
            .status
            .code(),
        Some(1)
    );
    assert!(ok(&dbbin(&url)
        .args(["review", "reject", &id, "--by", "a", "--reason", "typo"])
        .output()
        .unwrap())
    .contains("[rejected]"));
}

#[test]
fn stats_cli_captures_lists_exports_and_prunes() {
    let Some((_g, url)) = fresh_db() else { return };
    let db = qwendba::db::Db::connect(&url).unwrap();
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
    ok(&dbbin(&url).arg("init-db").output().unwrap());
    db.query("SELECT $1::int AS stats_cli_marker", &[&123i32])
        .unwrap();
    assert!(ok(&dbbin(&url).args(["stats", "snapshot"]).output().unwrap()).starts_with("stored "));
    assert!(count(&url, "stat_snapshots") > 0);
    assert!(ok(&dbbin(&url).args(["stats", "list"]).output().unwrap()).contains("statements"));
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("o.csv");
    ok(&dbbin(&url)
        .args(["stats", "export", "--csv"])
        .arg(&csv)
        .output()
        .unwrap());
    assert!(std::fs::read_to_string(&csv)
        .unwrap()
        .contains("stats_cli_marker"));
    let p: Value = serde_json::from_str(&ok(&dbbin(&url)
        .args(["profile-pgss", "--save"])
        .output()
        .unwrap()))
    .unwrap();
    assert!(p.is_array());
    assert!(ok(&dbbin(&url)
        .args(["stats", "prune", "--days", "0.000001"])
        .output()
        .unwrap())
    .starts_with("pruned "));
}
