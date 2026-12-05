//! Log parsers (port of `profiler/parsers.py`). Parse problems on a line are reported on stderr and the
//! line is skipped, as the Python parsers did.

use crate::models::QueryLog;
use crate::pyjson::{dumps, Opts};
use crate::ts::Ts;
use anyhow::{anyhow, bail, Result};
use regex::Regex;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::OnceLock;

fn line_prefix() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^(?P<timestamp>\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}\.\d{3})\s+(?P<tz>\S+)\s+\[(?P<pid>\d+)\]\s+(?P<level>\w+):\s+(?P<body>.*)$").unwrap()
    })
}

fn duration_statement() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?is)duration:\s*(?P<duration>[\d.]+)\s*ms\s+(?:statement|(?:execute\s+(?P<exec_name>\S+))):\s*(?P<statement>.*)$").unwrap()
    })
}

fn read_lines(path: &Path) -> Result<String> {
    if !path.exists() {
        bail!("Log file not found: {}", path.display());
    }
    Ok(std::fs::read_to_string(path)?)
}

/// Python's `str.splitlines(keepends=True)` restricted to `\n` terminators (what `readlines()` yields).
fn raw_lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

pub fn parse_postgres_text(text: &str, source: &str) -> Vec<QueryLog> {
    let lines = raw_lines(text);
    let strip_nl = |l: &str| l.strip_suffix('\n').unwrap_or(l).to_string();
    let (mut i, mut out) = (0, Vec::new());
    while i < lines.len() {
        let line = strip_nl(lines[i]);
        let Some(m) = line_prefix().captures(&line) else {
            i += 1;
            continue;
        };
        let mut body = m["body"].to_string();
        i += 1;
        while i < lines.len()
            && !line_prefix().is_match(lines[i].strip_suffix('\n').unwrap_or(lines[i]))
        {
            body.push('\n');
            body.push_str(&strip_nl(lines[i]));
            i += 1;
        }
        let Some(dm) = duration_statement().captures(&body) else {
            continue;
        };
        let ts = match Ts::strptime(&m["timestamp"], "%Y-%m-%d %H:%M:%S.%f") {
            Ok(t) => t,
            Err(e) => {
                eprintln!("Error parsing log entry: {e}");
                continue;
            }
        };
        let Ok(duration) = dm["duration"].parse::<f64>() else {
            eprintln!("Error parsing log entry: bad duration {}", &dm["duration"]);
            continue;
        };
        let mut query = dm
            .name("statement")
            .map_or("", |s| s.as_str())
            .trim()
            .to_string();
        if query.is_empty() {
            continue;
        }
        let tz = &m["tz"];
        if !tz.is_empty() && tz.to_uppercase() != "UTC" {
            query = format!("{query} /* pg_log_tz={tz} */");
        }
        out.push(QueryLog::new(ts, query, duration, source));
    }
    out
}

pub fn parse_postgres_file(path: &Path, source: &str) -> Result<Vec<QueryLog>> {
    Ok(parse_postgres_text(&read_lines(path)?, source))
}

fn py_float(v: &Value) -> Result<f64> {
    match v {
        Value::Number(n) => n.as_f64().ok_or_else(|| anyhow!("bad number")),
        Value::String(s) => s.trim().parse::<f64>().map_err(|e| anyhow!("{e}")),
        Value::Bool(b) => Ok(f64::from(u8::from(*b))),
        _ => bail!("float() argument must be a string or a real number"),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// pydantic lax-mode `int`.
fn opt_int(v: Option<&Value>) -> Result<Option<i64>> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => Ok(Some(i)),
            (None, Some(f)) if f.fract() == 0.0 => Ok(Some(f as i64)),
            _ => bail!("not an integer"),
        },
        Some(Value::String(s)) => Ok(Some(s.trim().parse::<i64>()?)),
        Some(Value::Bool(b)) => Ok(Some(i64::from(*b))),
        _ => bail!("not an integer"),
    }
}

fn opt_str(v: Option<&Value>) -> Result<Option<String>> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        _ => bail!("not a string"),
    }
}

/// pydantic lax-mode `bool`.
fn lax_bool(v: Option<&Value>) -> Result<bool> {
    match v {
        None => Ok(true),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => bail!("not a bool"),
        },
        Some(Value::String(s)) => match s.to_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Ok(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Ok(true),
            _ => bail!("not a bool"),
        },
        _ => bail!("not a bool"),
    }
}

fn json_entry(entry: &Value, source: &str, now: Ts) -> Result<QueryLog> {
    let obj = entry
        .as_object()
        .ok_or_else(|| anyhow!("entry is not an object"))?;
    let pick = ["timestamp", "time", "ts"]
        .iter()
        .map(|k| obj.get(*k))
        .find(|v| truthy(*v))
        .flatten();
    let ts = match pick {
        Some(Value::String(s)) => [
            "%Y-%m-%dT%H:%M:%S.%fZ",
            "%Y-%m-%d %H:%M:%S",
            "%Y-%m-%dT%H:%M:%S",
        ]
        .iter()
        .find_map(|f| Ts::strptime(s, f).ok())
        .unwrap_or(now),
        _ => now,
    };
    let dur_v = if truthy(obj.get("duration_ms")) {
        obj.get("duration_ms")
    } else {
        obj.get("latency_ms")
    };
    let duration = match dur_v {
        Some(v) if truthy(Some(v)) => py_float(v)?,
        _ => 0.0,
    };
    let query = match obj.get("query") {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        _ => bail!("query must be a string"),
    };
    let mut log = QueryLog::new(ts, query, duration, source);
    log.rows_returned = opt_int(obj.get("rows_returned"))?;
    log.rows_scanned = opt_int(obj.get("rows_scanned"))?;
    log.success = lax_bool(obj.get("success"))?;
    log.error_message = opt_str(obj.get("error"))?;
    log.database = opt_str(obj.get("database"))?;
    log.user = opt_str(obj.get("user"))?;
    Ok(log)
}

pub fn parse_json_text(text: &str, source: &str, now: Ts) -> Vec<QueryLog> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Err(e) => eprintln!("Error parsing JSON at line {}: {e}", n + 1),
            Ok(v) => match json_entry(&v, source, now) {
                Ok(l) => out.push(l),
                Err(e) => eprintln!("Error processing entry at line {}: {e}", n + 1),
            },
        }
    }
    out
}

fn vector_entry(v: &Value, now: Ts) -> Result<QueryLog> {
    let obj = v
        .as_object()
        .ok_or_else(|| anyhow!("entry is not an object"))?;
    let ts = match obj.get("timestamp") {
        Some(Value::String(s)) if !s.is_empty() => Ts::from_iso(s)?,
        _ => now,
    };
    let g = |k: &str| obj.get(k).cloned().unwrap_or(Value::Null);
    let query = dumps(
        &json!({"collection": g("collection"), "query_vector": "[...]", "top_k": g("top_k"), "filter": g("filter")}),
        Opts {
            indent: None,
            sort_keys: false,
            ensure_ascii: true,
        },
    );
    let latency = match obj.get("latency_ms") {
        None | Some(Value::Null) => 0.0,
        Some(v) => py_float(v)?,
    };
    let mut log = QueryLog::new(ts, query, latency, "vector_db");
    log.query_type = Some("VECTOR_SEARCH".into());
    log.rows_returned = opt_int(obj.get("results_count"))?;
    log.success = obj.get("status").and_then(Value::as_str) == Some("success");
    log.error_message = opt_str(obj.get("error"))?;
    Ok(log)
}

pub fn parse_vector_text(text: &str, now: Ts) -> Vec<QueryLog> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line)
            .map_err(anyhow::Error::from)
            .and_then(|v| vector_entry(&v, now))
        {
            Ok(l) => out.push(l),
            Err(e) => eprintln!("Error parsing vector DB log entry: {e}"),
        }
    }
    out
}

/// `get_parser(source_type, log_format)` + `parse_file`.
pub fn parse_file(
    path: &Path,
    source_type: &str,
    log_format: &str,
    now: Ts,
) -> Result<Vec<QueryLog>> {
    match (source_type, log_format) {
        ("postgres_logs", "json") => Ok(parse_json_text(&read_lines(path)?, "postgres", now)),
        ("postgres_logs", _) => parse_postgres_file(path, "postgres"),
        ("vector_logs", _) => Ok(parse_vector_text(&read_lines(path)?, now)),
        ("application_logs", _) => Ok(parse_json_text(&read_lines(path)?, "application", now)),
        (other, _) => bail!("Unknown source type: {other}"),
    }
}
