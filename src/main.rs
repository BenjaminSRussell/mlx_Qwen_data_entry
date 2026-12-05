use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use qwendba::aggregator::WorkloadAggregator;
use qwendba::evaluators::{evaluate_rag, evaluate_slo, load_dataset, SloMetrics, SloThresholds};
use qwendba::fingerprint::QueryFingerprinter;
use qwendba::models::{EvalResult, WorkloadSnapshot};
use qwendba::parsers::parse_file;
use qwendba::prompt::PromptBuilder;
use qwendba::pyjson::{dumps, Opts};
use qwendba::stub::generate_recommendation;
use qwendba::ts::Ts;
use serde_json::Value;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "qwendba",
    about = "Qwen-DBA: workload profiling, prompt building and evaluation (Rust)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print the fingerprint, hash, type and tables of a SQL statement.
    Fingerprint { sql: String },
    /// Parse a query log and print the aggregated workload snapshots as JSON.
    Profile {
        #[arg(long)]
        log: PathBuf,
        #[arg(long, default_value = "postgres_logs")]
        source_type: String,
        #[arg(long, default_value = "text")]
        log_format: String,
        #[arg(long, default_value_t = 60)]
        window_minutes: i64,
        #[arg(long, default_value_t = 5)]
        min_query_count: usize,
        /// Snapshot timestamp (ISO-8601); defaults to now.
        #[arg(long)]
        now: Option<String>,
    },
    /// Build the analysis prompt from a snapshots JSON file (output of `profile`).
    Prompt {
        #[arg(long)]
        snapshots: PathBuf,
        #[arg(long)]
        evals: Option<PathBuf>,
        #[arg(long)]
        schema: Option<PathBuf>,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        focus: Vec<String>,
        #[arg(long)]
        date: Option<String>,
        #[arg(long)]
        system: bool,
    },
    /// RAG accuracy (MRR, precision@10, recall@10) over a golden dataset.
    EvalRag {
        #[arg(long)]
        dataset: PathBuf,
    },
    /// SLO compliance check over supplied averages. Exits 1 when the SLO is violated.
    EvalSlo {
        #[arg(long)]
        avg_p95: f64,
        #[arg(long)]
        avg_p99: f64,
        #[arg(long, default_value_t = 0.0)]
        avg_error_rate: f64,
        #[arg(long, default_value_t = 0)]
        total_queries: i64,
        #[arg(long, default_value_t = 0)]
        total_errors: i64,
        #[arg(long, default_value_t = 500.0)]
        p95_threshold_ms: f64,
        #[arg(long, default_value_t = 1000.0)]
        p99_threshold_ms: f64,
        #[arg(long, default_value_t = 0.001)]
        error_rate_threshold: f64,
    },
    /// Stub architect: propose a reviewable EXPLAIN for the highest-impact snapshot.
    Recommend {
        #[arg(long)]
        snapshots: Option<PathBuf>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        now: Option<String>,
    },
}

fn read_json(p: &PathBuf) -> Result<Value> {
    serde_json::from_str(&std::fs::read_to_string(p).with_context(|| p.display().to_string())?)
        .with_context(|| format!("invalid JSON in {}", p.display()))
}

fn snapshots(p: &PathBuf) -> Result<Vec<WorkloadSnapshot>> {
    let Value::Array(a) = read_json(p)? else {
        bail!("{} must hold a JSON array", p.display())
    };
    a.iter().map(WorkloadSnapshot::from_json).collect()
}

fn ts_arg(s: &Option<String>) -> Result<Ts> {
    s.as_deref().map_or_else(|| Ok(Ts::now()), Ts::from_iso)
}

fn pretty(v: &Value) -> String {
    dumps(
        v,
        Opts {
            indent: Some(2),
            sort_keys: false,
            ensure_ascii: false,
        },
    )
}

fn run() -> Result<u8> {
    match Cli::parse().cmd {
        Cmd::Fingerprint { sql } => {
            let f = QueryFingerprinter::default();
            let v = serde_json::json!({
                "fingerprint": f.fingerprint(&sql),
                "hash": f.get_query_hash(&sql),
                "type": f.extract_query_type(&sql),
                "tables": f.extract_tables(&sql),
            });
            println!("{}", pretty(&v));
        }
        Cmd::Profile {
            log,
            source_type,
            log_format,
            window_minutes,
            min_query_count,
            now,
        } => {
            let now = ts_arg(&now)?;
            let mut logs = parse_file(&log, &source_type, &log_format, now)?;
            let agg = WorkloadAggregator {
                window_minutes,
                min_query_count,
                ..Default::default()
            };
            let snaps = agg.aggregate(&mut logs, now);
            println!(
                "{}",
                pretty(&Value::Array(
                    snaps.iter().map(WorkloadSnapshot::to_json).collect()
                ))
            );
        }
        Cmd::Prompt {
            snapshots: s,
            evals,
            schema,
            config,
            focus,
            date,
            system,
        } => {
            let b = PromptBuilder::default();
            if system {
                println!("{}", b.build_system_prompt());
                return Ok(0);
            }
            let evals: Vec<EvalResult> = match evals {
                None => vec![],
                Some(p) => match read_json(&p)? {
                    Value::Array(a) => {
                        a.iter().map(EvalResult::from_json).collect::<Result<_>>()?
                    }
                    _ => bail!("evals must be a JSON array"),
                },
            };
            let schema = schema.as_ref().map(read_json).transpose()?;
            let config = config.as_ref().map(read_json).transpose()?;
            print!(
                "{}",
                b.build_analysis_prompt(
                    &snapshots(&s)?,
                    &evals,
                    schema.as_ref(),
                    config.as_ref(),
                    &focus,
                    ts_arg(&date)?
                )
            );
        }
        Cmd::EvalRag { dataset } => println!("{}", pretty(&evaluate_rag(&load_dataset(&dataset)?))),
        Cmd::EvalSlo {
            avg_p95,
            avg_p99,
            avg_error_rate,
            total_queries,
            total_errors,
            p95_threshold_ms,
            p99_threshold_ms,
            error_rate_threshold,
        } => {
            let m = SloMetrics {
                avg_p95_latency: avg_p95,
                avg_p99_latency: avg_p99,
                avg_error_rate,
                total_queries,
                total_errors,
            };
            let r = evaluate_slo(
                Some(&m),
                &SloThresholds {
                    p95_ms: p95_threshold_ms,
                    p99_ms: p99_threshold_ms,
                    error_rate: error_rate_threshold,
                },
            );
            println!("{}", pretty(&r));
            if r["slo_passed"] != Value::Bool(true) {
                return Ok(1);
            }
        }
        Cmd::Recommend {
            snapshots: s,
            id,
            now,
        } => {
            let snaps = s.as_ref().map(snapshots).transpose()?.unwrap_or_default();
            let id = id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            println!(
                "{}",
                pretty(&generate_recommendation(&snaps, &id, ts_arg(&now)?))
            );
        }
    }
    Ok(0)
}

fn main() {
    match run() {
        Ok(c) => std::process::exit(i32::from(c)),
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(2);
        }
    }
}
