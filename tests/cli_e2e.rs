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
