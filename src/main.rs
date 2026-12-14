use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use qwendba::aggregator::WorkloadAggregator;
use qwendba::architect::{create_recommendation, parse_response};
use qwendba::db::Db;
use qwendba::evaluators::{evaluate_rag, evaluate_slo, load_dataset, SloMetrics, SloThresholds};
use qwendba::fingerprint::QueryFingerprinter;
use qwendba::models::{EvalResult, WorkloadSnapshot};
use qwendba::parsers::parse_file;
use qwendba::pgss::StatSnapshotStore;
use qwendba::profiler::{
    capture_stat_history, commit_pending_capture, run_all_evaluations,
    snapshots_from_pg_stat_statements, HarnessOptions, PgssSettings,
};
use qwendba::prompt::PromptBuilder;
use qwendba::pyjson::{dumps, Opts, PyValue};
use qwendba::review::{ProposeArgs, ReviewQueue};
use qwendba::store;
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
    /// Metrics database (postgresql://user:pass@host:port/db; `postgresql+psycopg2://` also accepted).
    #[arg(long, env = "QWEN_DBA_DATABASE_URL", global = true)]
    database_url: Option<String>,
    /// Primary database that proposals are applied to and pg_stat_statements is read from (default: the metrics database).
    #[arg(long, env = "QWEN_DBA_PRIMARY_URL", global = true)]
    primary_url: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum ReviewCmd {
    /// Queue a write for review (unparseable SQL is queued too but can never be applied).
    Propose {
        #[arg(long)]
        sql: Option<String>,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long)]
        current_file: Option<PathBuf>,
        #[arg(long)]
        title: String,
        #[arg(long)]
        confidence: Option<f64>,
        #[arg(long, default_value = "primary")]
        target: String,
        #[arg(long = "by")]
        actor: Option<String>,
    },
    List {
        #[arg(long)]
        status: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: i64,
    },
    Show {
        proposal_id: String,
    },
    Approve {
        proposal_id: String,
        #[arg(long = "by")]
        actor: String,
        #[arg(long)]
        reason: Option<String>,
    },
    Reject {
        proposal_id: String,
        #[arg(long = "by")]
        actor: String,
        #[arg(long)]
        reason: String,
    },
    /// Run the approved SQL on its target database in one transaction. Needs --confirm.
    Apply {
        proposal_id: String,
        #[arg(long = "by")]
        actor: String,
        #[arg(long)]
        confirm: bool,
    },
    Audit {
        proposal_id: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: i64,
    },
}

#[derive(Subcommand)]
enum StatsCmd {
    /// Store one pg_stat_statements capture.
    Snapshot,
    List {
        #[arg(long, default_value_t = 20)]
        limit: i64,
    },
    Prune {
        #[arg(long)]
        days: Option<f64>,
    },
    Export {
        #[arg(long)]
        csv: PathBuf,
    },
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
        /// Also write the snapshots to the metrics database.
        #[arg(long)]
        save: bool,
    },
    /// Read workload from pg_stat_statements (deltas against the previous stored capture) instead of a log.
    ProfilePgss {
        #[arg(long)]
        save: bool,
        #[arg(long, default_value_t = 1)]
        min_calls: i64,
        #[arg(long)]
        no_deltas: bool,
        #[arg(long)]
        reset_after_read: bool,
        #[arg(long, default_value_t = 30.0)]
        retention_days: f64,
    },
    /// Create the qwen_dba schema (idempotent).
    InitDb,
    /// Row counts of the qwen_dba tables.
    Status,
    /// Run the evaluations (RAG when --rag-dataset is given, SLO from the last hour of snapshots) and store the results.
    Eval {
        #[arg(long)]
        rag_dataset: Option<PathBuf>,
        #[arg(long, default_value_t = 500.0)]
        p95_threshold_ms: f64,
        #[arg(long, default_value_t = 1000.0)]
        p99_threshold_ms: f64,
        #[arg(long, default_value_t = 0.001)]
        error_rate_threshold: f64,
        #[arg(long)]
        business_metric: Option<String>,
    },
    /// Human review queue for proposed writes.
    #[command(subcommand)]
    Review(ReviewCmd),
    /// pg_stat_statements capture history.
    #[command(subcommand)]
    Stats(StatsCmd),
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
    /// Stub architect: propose a reviewable EXPLAIN for the highest-impact snapshot. With `--model-response`,
    /// build the recommendation from a saved model reply instead, as the Qwen architect does.
    Recommend {
        #[arg(long, conflicts_with = "model_response")]
        snapshots: Option<PathBuf>,
        /// A saved model reply: parse its JSON object and build the recommendation from it.
        #[arg(long)]
        model_response: Option<PathBuf>,
        /// Recorded as `model_name` (with `--model-response`).
        #[arg(
            long,
            default_value = "Qwen/Qwen2.5-7B-Instruct",
            requires = "model_response"
        )]
        model_name: String,
        /// Recorded as `model_version`, the model quantization (with `--model-response`).
        #[arg(long, default_value = "4bit", requires = "model_response")]
        model_version: String,
        /// Load the top snapshots from the metrics database and store the recommendation there.
        #[arg(long)]
        db: bool,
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

type Urls = (Option<String>, Option<String>);

fn metrics(u: &Urls) -> Result<Db> {
    Db::connect(u.0.as_deref().ok_or_else(|| {
        anyhow::anyhow!("no database: pass --database-url or set QWEN_DBA_DATABASE_URL")
    })?)
}

fn primary_url(u: &Urls) -> Result<String> {
    u.1.clone().or_else(|| u.0.clone()).ok_or_else(|| {
        anyhow::anyhow!(
            "no database: pass --primary-url/--database-url or set QWEN_DBA_PRIMARY_URL"
        )
    })
}

fn run() -> Result<u8> {
    let cli = Cli::parse();
    let cli_urls: Urls = (cli.database_url.clone(), cli.primary_url.clone());
    match cli.cmd {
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
            save,
        } => {
            let now = ts_arg(&now)?;
            let mut logs = parse_file(&log, &source_type, &log_format, now)?;
            let agg = WorkloadAggregator {
                window_minutes,
                min_query_count,
                ..Default::default()
            };
            let snaps = agg.aggregate(&mut logs, now);
            if save {
                let n = store::save_snapshots(&metrics(&cli_urls)?, &snaps);
                eprintln!("Saved {n} workload snapshots");
            }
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
            model_response: Some(path),
            model_name,
            model_version,
            db: use_db,
            id,
            now,
            ..
        } => {
            let text =
                std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
            let Some(PyValue::Dict(data)) = parse_response(&text)?.filter(PyValue::truthy) else {
                eprintln!("Failed to parse recommendation from model response");
                return Ok(1);
            };
            let id = id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let rec = match create_recommendation(
                &data,
                &id,
                ts_arg(&now)?,
                Some(&model_name),
                Some(&model_version),
            ) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("Error generating recommendation: {}: {e}", e.class_name());
                    return Ok(1);
                }
            };
            if use_db && !store::save_recommendation(&metrics(&cli_urls)?, &rec.to_json()) {
                return Ok(2);
            }
            println!("{}", rec.to_pretty());
        }
        Cmd::Recommend {
            snapshots: s,
            db: use_db,
            id,
            now,
            ..
        } => {
            let snaps = if use_db {
                store::load_recent_workload_snapshots(&metrics(&cli_urls)?, 50)?
            } else {
                s.as_ref().map(snapshots).transpose()?.unwrap_or_default()
            };
            let id = id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let rec = generate_recommendation(&snaps, &id, ts_arg(&now)?);
            if use_db && !store::save_recommendation(&metrics(&cli_urls)?, &rec) {
                return Ok(2);
            }
            println!("{}", pretty(&rec));
        }
        Cmd::InitDb => {
            metrics(&cli_urls)?.init_schema()?;
            println!("qwen_dba schema initialized");
        }
        Cmd::Status => {
            for (name, n) in store::status_counts(&metrics(&cli_urls)?)? {
                println!("{name}: {n}");
            }
        }
        Cmd::ProfilePgss {
            save,
            min_calls,
            no_deltas,
            reset_after_read,
            retention_days,
        } => {
            let (m, t) = (metrics(&cli_urls)?, Db::connect(&primary_url(&cli_urls)?)?);
            let st = PgssSettings {
                min_calls,
                use_deltas: !no_deltas,
                reset_after_read,
                retention_days,
                ..Default::default()
            };
            let (snaps, pending) = snapshots_from_pg_stat_statements(&m, &t, &st, Ts::now())?;
            if save {
                let n = store::save_snapshots(&m, &snaps);
                let (stored, pruned) = commit_pending_capture(&m, &t, &st, pending)?;
                eprintln!("Saved {n} workload snapshots; stored {stored} pg_stat_statements rows (pruned {pruned} old)");
            }
            println!(
                "{}",
                pretty(&Value::Array(
                    snaps.iter().map(WorkloadSnapshot::to_json).collect()
                ))
            );
        }
        Cmd::Eval {
            rag_dataset,
            p95_threshold_ms,
            p99_threshold_ms,
            error_rate_threshold,
            business_metric,
        } => {
            let o = HarnessOptions {
                rag_dataset: rag_dataset.as_deref(),
                slo: SloThresholds {
                    p95_ms: p95_threshold_ms,
                    p99_ms: p99_threshold_ms,
                    error_rate: error_rate_threshold,
                },
                business_metric: business_metric.as_deref(),
            };
            let results = run_all_evaluations(&metrics(&cli_urls)?, &o, Ts::now())?;
            println!("{}", pretty(&Value::Array(results)));
        }
        Cmd::Review(rc) => return review(rc, &cli_urls),
        Cmd::Stats(sc) => return stats(sc, &cli_urls),
    }
    Ok(0)
}

fn review_queue(u: &Urls) -> Result<ReviewQueue> {
    let target = primary_url(u)?;
    Ok(ReviewQueue::new(
        metrics(u)?,
        Some(Box::new(move |_| Db::connect(&target))),
        None,
    ))
}

fn print_proposal(p: &qwendba::review::Proposal) {
    println!("{} [{}] {}", p.proposal_id, p.status, p.title);
    if !p.parse_ok {
        println!(
            "  does not parse: {}",
            p.parse_error.as_deref().unwrap_or("")
        );
    }
    for d in &p.destructive {
        println!("  DESTRUCTIVE: {d}");
    }
    println!("{}", p.diff());
}

fn review(rc: ReviewCmd, u: &Urls) -> Result<u8> {
    let q = review_queue(u)?;
    let run = |r: Result<qwendba::review::Proposal>| -> Result<u8> {
        match r {
            Ok(p) => {
                print_proposal(&p);
                Ok(0)
            }
            Err(e) if e.downcast_ref::<qwendba::review::ReviewError>().is_some() => {
                eprintln!("refused: {e}");
                Ok(1)
            }
            Err(e) => Err(e),
        }
    };
    match rc {
        ReviewCmd::Propose {
            sql,
            file,
            current_file,
            title,
            confidence,
            target,
            actor,
        } => {
            let sql = match (sql, file) {
                (Some(s), None) => s,
                (None, Some(f)) => std::fs::read_to_string(f)?,
                _ => bail!("give exactly one of --sql / --file"),
            };
            let cur = current_file.map(std::fs::read_to_string).transpose()?;
            let args = ProposeArgs {
                confidence,
                current_sql: cur.as_deref(),
                target_db: Some(&target),
                actor: actor.as_deref(),
                ..Default::default()
            };
            run(q.propose(&sql, &title, &args))
        }
        ReviewCmd::List { status, limit } => {
            for p in q.list(status.as_deref(), limit)? {
                println!(
                    "{}\t{}\t{}\t{}",
                    p.proposal_id,
                    p.status,
                    p.created_at.iso(),
                    p.title
                );
            }
            Ok(0)
        }
        ReviewCmd::Show { proposal_id } => run(q.get(&proposal_id)),
        ReviewCmd::Approve {
            proposal_id,
            actor,
            reason,
        } => run(q.approve(&proposal_id, &actor, reason.as_deref())),
        ReviewCmd::Reject {
            proposal_id,
            actor,
            reason,
        } => run(q.reject(&proposal_id, &actor, &reason)),
        ReviewCmd::Apply {
            proposal_id,
            actor,
            confirm,
        } => {
            if !confirm {
                print_proposal(&q.get(&proposal_id)?);
                eprintln!("not applied: review the diff above, then re-run with --confirm");
                return Ok(1);
            }
            run(q.apply(&proposal_id, &actor, true))
        }
        ReviewCmd::Audit { proposal_id, limit } => {
            println!(
                "{}",
                pretty(&Value::Array(q.audit_log(proposal_id.as_deref(), limit)?))
            );
            Ok(0)
        }
    }
}

fn stats(sc: StatsCmd, u: &Urls) -> Result<u8> {
    let m = metrics(u)?;
    let st = StatSnapshotStore::new(&m);
    match sc {
        StatsCmd::Snapshot => {
            let n = capture_stat_history(
                &m,
                &Db::connect(&primary_url(u)?)?,
                &PgssSettings::default(),
            )?;
            println!("stored {n} statements");
        }
        StatsCmd::List { limit } => {
            for (ts, n, calls) in st.captures(limit)? {
                println!("{}\t{n} statements\t{calls} calls", ts.iso());
            }
        }
        StatsCmd::Prune { days } => println!(
            "pruned {} rows",
            st.prune(
                Some(days.unwrap_or(PgssSettings::default().retention_days)),
                None,
                None
            )?
        ),
        StatsCmd::Export { csv } => println!(
            "wrote {} rows to {}",
            st.export_csv(&csv, None, None)?,
            csv.display()
        ),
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
