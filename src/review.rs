//! `qwen_dba.proposed_writes` review queue with an audit log (port of `review/queue.py`).
//!
//! Lifecycle: propose -> pending --approve--> approved --apply(confirm)--> applied | failed;
//! pending/approved --reject(reason)--> rejected. Rules enforced here, not in the UI:
//! - with review mode on (`REVIEW_MODE=1`, the default) a proposal can only be applied once approved;
//! - `apply` always needs `confirm`;
//! - SQL that does not parse can never be applied or approved;
//! - rejecting needs a reason; every action (including blocked applies) is written to `review_audit`.

use crate::db::{f, parse_ts, text, Db};
use crate::pyjson::{dumps, Opts};
use crate::sqlcheck::{check_sql, render_diff};
use crate::ts::Ts;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};

pub const STATUSES: [&str; 5] = ["pending", "approved", "rejected", "applied", "failed"];

/// A review action was refused (wrong state, missing confirm/reason, bad SQL).
#[derive(Debug)]
pub struct ReviewError(pub String);

impl std::fmt::Display for ReviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ReviewError {}

fn refuse<T>(msg: impl Into<String>) -> Result<T> {
    Err(ReviewError(msg.into()).into())
}

/// `REVIEW_MODE` env (1/0, true/false) wins over the config value; default **on**.
pub fn review_mode_enabled(config_value: Option<bool>) -> bool {
    review_mode_from(std::env::var("REVIEW_MODE").ok().as_deref(), config_value)
}

pub fn review_mode_from(env: Option<&str>, config_value: Option<bool>) -> bool {
    match env.map(str::trim).filter(|e| !e.is_empty()) {
        Some(e) => !matches!(e.to_lowercase().as_str(), "0" | "false" | "no" | "off"),
        None => config_value.unwrap_or(true),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Proposal {
    pub proposal_id: String,
    pub status: String,
    pub title: String,
    pub sql: String,
    pub current_sql: Option<String>,
    pub confidence: Option<f64>,
    pub source: String,
    pub recommendation_id: Option<String>,
    pub target_db: String,
    pub parse_ok: bool,
    pub parse_error: Option<String>,
    pub destructive: Vec<String>,
    pub created_at: Ts,
    pub reviewed_by: Option<String>,
    pub reviewed_at: Option<Ts>,
    pub reason: Option<String>,
    pub applied_by: Option<String>,
    pub applied_at: Option<Ts>,
    pub apply_error: Option<String>,
}

impl Proposal {
    pub fn diff(&self) -> String {
        render_diff(self.current_sql.as_deref(), &self.sql, 3)
    }

    pub fn to_json(&self) -> Value {
        let ts = |t: &Option<Ts>| t.map_or(Value::Null, |t| json!(t.iso()));
        json!({
            "proposal_id": self.proposal_id, "status": self.status, "title": self.title, "sql": self.sql,
            "current_sql": self.current_sql, "confidence": self.confidence, "source": self.source,
            "recommendation_id": self.recommendation_id, "target_db": self.target_db, "parse_ok": self.parse_ok,
            "parse_error": self.parse_error, "destructive": self.destructive, "created_at": self.created_at.iso(),
            "reviewed_by": self.reviewed_by, "reviewed_at": ts(&self.reviewed_at), "reason": self.reason,
            "applied_by": self.applied_by, "applied_at": ts(&self.applied_at), "apply_error": self.apply_error,
        })
    }
}

const COLS: &str = "proposal_id, status, title, sql, current_sql, confidence::float8, source, recommendation_id, target_db, \
    parse_ok, parse_error, destructive::text, created_at::text, reviewed_by, reviewed_at::text, reason, applied_by, \
    applied_at::text, apply_error";

fn to_proposal(r: &tokio_postgres::Row) -> Result<Proposal> {
    let opt_ts = |i| -> Result<Option<Ts>> { text(r, i)?.map(|s| parse_ts(&s)).transpose() };
    let destructive: Vec<String> = serde_json::from_str::<Vec<String>>(&r.get::<_, String>(11))?;
    Ok(Proposal {
        proposal_id: r.get(0),
        status: r.get(1),
        title: r.get(2),
        sql: r.get(3),
        current_sql: text(r, 4)?,
        confidence: f(r, 5)?,
        source: r.get(6),
        recommendation_id: text(r, 7)?,
        target_db: r.get(8),
        parse_ok: r.get(9),
        parse_error: text(r, 10)?,
        destructive,
        created_at: parse_ts(&r.get::<_, String>(12))?,
        reviewed_by: text(r, 13)?,
        reviewed_at: opt_ts(14)?,
        reason: text(r, 15)?,
        applied_by: text(r, 16)?,
        applied_at: opt_ts(17)?,
        apply_error: text(r, 18)?,
    })
}

fn jtext(v: &Value) -> String {
    dumps(
        v,
        Opts {
            indent: None,
            sort_keys: false,
            ensure_ascii: true,
        },
    )
}

pub type TargetFactory = Box<dyn Fn(&str) -> Result<Db>>;

/// Queue backed by the metrics DB; `apply` runs SQL on `target(name)`.
pub struct ReviewQueue {
    pub db: Db,
    pub target: Option<TargetFactory>,
    pub review_mode: bool,
}

#[derive(Default)]
pub struct ProposeArgs<'a> {
    pub confidence: Option<f64>,
    pub current_sql: Option<&'a str>,
    pub source: Option<&'a str>,
    pub recommendation_id: Option<&'a str>,
    pub target_db: Option<&'a str>,
    pub actor: Option<&'a str>,
}

impl ReviewQueue {
    pub fn new(db: Db, target: Option<TargetFactory>, review_mode: Option<bool>) -> Self {
        ReviewQueue {
            db,
            target,
            review_mode: review_mode_enabled(review_mode),
        }
    }

    fn audit(
        &self,
        proposal_id: &str,
        action: &str,
        actor: Option<&str>,
        reason: Option<&str>,
        details: &Value,
    ) -> Result<()> {
        let d = jtext(details);
        self.db.execute(
            "INSERT INTO qwen_dba.review_audit (proposal_id, action, actor, reason, details) VALUES ($1, $2, $3, $4, $5::text::jsonb)",
            &[&proposal_id, &action, &actor, &reason, &d],
        )?;
        Ok(())
    }

    pub fn audit_log(&self, proposal_id: Option<&str>, limit: i64) -> Result<Vec<Value>> {
        let base = "SELECT ts::text, proposal_id, action, actor, reason, details::text FROM qwen_dba.review_audit";
        let rows = match proposal_id {
            Some(p) => self.db.query(
                &format!("{base} WHERE proposal_id = $1 ORDER BY id DESC LIMIT $2"),
                &[&p, &limit],
            )?,
            None => self
                .db
                .query(&format!("{base} ORDER BY id DESC LIMIT $1"), &[&limit])?,
        };
        rows.iter()
            .map(|r| {
                Ok(json!({
                    "ts": parse_ts(&r.get::<_, String>(0))?.iso(), "proposal_id": r.get::<_, String>(1), "action": r.get::<_, String>(2),
                    "actor": text(r, 3)?, "reason": text(r, 4)?, "details": serde_json::from_str::<Value>(&r.get::<_, String>(5))?,
                }))
            })
            .collect()
    }

    pub fn get(&self, proposal_id: &str) -> Result<Proposal> {
        let rows = self.db.query(
            &format!("SELECT {COLS} FROM qwen_dba.proposed_writes WHERE proposal_id = $1"),
            &[&proposal_id],
        )?;
        match rows.first() {
            Some(r) => to_proposal(r),
            None => refuse(format!("no proposal {proposal_id:?}")),
        }
    }

    pub fn list(&self, status: Option<&str>, limit: i64) -> Result<Vec<Proposal>> {
        let base = format!("SELECT {COLS} FROM qwen_dba.proposed_writes");
        let order = "ORDER BY created_at DESC, id DESC";
        let rows = match status {
            Some(s) => self.db.query(
                &format!("{base} WHERE status = $1 {order} LIMIT $2"),
                &[&s, &limit],
            )?,
            None => self
                .db
                .query(&format!("{base} {order} LIMIT $1"), &[&limit])?,
        };
        rows.iter().map(to_proposal).collect()
    }

    /// Queue a write. Unparseable SQL is queued too (so it is visible) but can't be applied.
    pub fn propose(&self, sql: &str, title: &str, a: &ProposeArgs) -> Result<Proposal> {
        let chk = check_sql(Some(sql));
        let pid = format!("pw-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let source = a.source.unwrap_or("manual");
        let target = a.target_db.unwrap_or("primary");
        let destr = jtext(&json!(chk.destructive));
        self.db.with_tx(|db| {
            db.execute(
                "INSERT INTO qwen_dba.proposed_writes (proposal_id, status, title, sql, current_sql, confidence, source, \
                 recommendation_id, target_db, parse_ok, parse_error, destructive) VALUES ($1, 'pending', $2, $3, $4, $5::float8, \
                 $6, $7, $8, $9, $10, $11::text::jsonb)",
                &[&pid, &title, &sql, &a.current_sql, &a.confidence, &source, &a.recommendation_id, &target, &chk.ok, &chk.error, &destr],
            )?;
            let details = json!({"parse_ok": chk.ok, "parse_error": chk.error, "destructive": chk.destructive,
                "statement_types": chk.statement_types, "confidence": a.confidence});
            let d = jtext(&details);
            let actor = a.actor.unwrap_or(source);
            db.execute(
                "INSERT INTO qwen_dba.review_audit (proposal_id, action, actor, reason, details) VALUES ($1, 'propose', $2, NULL, $3::text::jsonb)",
                &[&pid, &actor, &d],
            )?;
            Ok(())
        })?;
        self.get(&pid)
    }

    fn transition(
        &self,
        id: &str,
        allowed_from: &[&str],
        new_status: &str,
        actor: &str,
        reason: Option<&str>,
        action: &str,
    ) -> Result<Proposal> {
        let p = self.get(id)?;
        if !allowed_from.contains(&p.status.as_str()) {
            return refuse(format!(
                "{id} is {}; can only {action} from {}",
                p.status,
                allowed_from.join(", ")
            ));
        }
        self.db.with_tx(|db| {
            let n = db.execute(
                "UPDATE qwen_dba.proposed_writes SET status = $1, reviewed_by = $2, reviewed_at = NOW(), reason = $3, updated_at = NOW() \
                 WHERE proposal_id = $4 AND status = $5",
                &[&new_status, &actor, &reason, &id, &p.status],
            )?;
            if n != 1 {
                return refuse(format!("{id} changed concurrently; reload and retry"));
            }
            let d = jtext(&json!({"from": p.status, "to": new_status}));
            db.execute(
                "INSERT INTO qwen_dba.review_audit (proposal_id, action, actor, reason, details) VALUES ($1, $2, $3, $4, $5::text::jsonb)",
                &[&id, &action, &actor, &reason, &d],
            )?;
            Ok(())
        })?;
        self.get(id)
    }

    pub fn approve(&self, id: &str, actor: &str, reason: Option<&str>) -> Result<Proposal> {
        if actor.is_empty() {
            return refuse("approve needs a reviewer name");
        }
        let p = self.get(id)?;
        if !p.parse_ok {
            return refuse(format!(
                "{id} does not parse ({}); reject it instead",
                p.parse_error.as_deref().unwrap_or("None")
            ));
        }
        self.transition(id, &["pending"], "approved", actor, reason, "approve")
    }

    pub fn reject(&self, id: &str, actor: &str, reason: &str) -> Result<Proposal> {
        if actor.is_empty() {
            return refuse("reject needs a reviewer name");
        }
        if reason.trim().is_empty() {
            return refuse("reject needs a reason");
        }
        self.transition(
            id,
            &["pending", "approved"],
            "rejected",
            actor,
            Some(reason.trim()),
            "reject",
        )
    }

    /// Run the proposal's SQL on its target DB in one transaction.
    pub fn apply(&self, id: &str, actor: &str, confirm: bool) -> Result<Proposal> {
        let p = self.get(id)?;
        let problem = if !confirm {
            Some("apply requires explicit confirmation".to_string())
        } else if !p.parse_ok {
            Some(format!(
                "SQL does not parse: {}",
                p.parse_error.as_deref().unwrap_or("None")
            ))
        } else if !check_sql(Some(&p.sql)).ok {
            Some("SQL does not parse".to_string()) // re-check: never trust the stored flag alone
        } else if self.review_mode && p.status != "approved" {
            Some(format!(
                "review mode is on and {id} is {}, not approved",
                p.status
            ))
        } else if !self.review_mode && p.status != "pending" && p.status != "approved" {
            Some(format!("{id} is {}", p.status))
        } else {
            None
        };
        if let Some(problem) = problem {
            self.audit(
                id,
                "apply_blocked",
                Some(actor),
                Some(&problem),
                &json!({"status": p.status, "review_mode": self.review_mode, "confirm": confirm}),
            )?;
            return refuse(problem);
        }
        let Some(factory) = &self.target else {
            return refuse("no target database configured for apply");
        };
        // Claim first, in its own committed transaction: only the apply that moves the row from the
        // state it was checked in to 'applying' may run the write. A second apply, or a reject, that
        // races in sees 'applying' and is refused, so an approved write can never run twice.
        self.db.with_tx(|db| {
            let n = db.execute(
                "UPDATE qwen_dba.proposed_writes SET status = 'applying', updated_at = NOW() \
                 WHERE proposal_id = $1 AND status = $2",
                &[&id, &p.status],
            )?;
            if n != 1 {
                return refuse(format!("{id} changed concurrently; reload and retry"));
            }
            Ok(())
        })?;
        let error = match factory(&p.target_db).and_then(|t| t.with_tx(|t| t.batch(&p.sql))) {
            Ok(()) => None,
            Err(e) => Some(
                e.to_string()
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(500)
                    .collect::<String>(),
            ),
        };
        let status = if error.is_some() { "failed" } else { "applied" };
        self.db.with_tx(|db| {
            let done = db.execute(
                "UPDATE qwen_dba.proposed_writes SET status = $1, applied_by = $2, applied_at = NOW(), apply_error = $3, updated_at = NOW() WHERE proposal_id = $4 AND status = 'applying'",
                &[&status, &actor, &error, &id],
            )?;
            if done != 1 {
                return refuse(format!("{id} was not in 'applying' when the write finished"));
            }
            let d = jtext(&json!({"from": p.status, "review_mode": self.review_mode, "destructive": p.destructive}));
            let action = if error.is_some() { "apply_failed" } else { "apply" };
            db.execute(
                "INSERT INTO qwen_dba.review_audit (proposal_id, action, actor, reason, details) VALUES ($1, $2, $3, $4, $5::text::jsonb)",
                &[&id, &action, &actor, &error, &d],
            )?;
            Ok(())
        })?;
        let result = self.get(id)?;
        match error {
            Some(e) => Err(anyhow!(ReviewError(format!(
                "apply failed (rolled back): {e}"
            )))),
            None => Ok(result),
        }
    }
}
