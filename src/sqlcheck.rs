//! Parse, classify and diff proposed SQL with the real PostgreSQL parser (port of `review/sqlcheck.py`;
//! `pg_query` wraps libpg_query, the same parser `pglast` wraps).

use pg_query::protobuf::{AlterTableType, ObjectType};
use pg_query::NodeEnum;
use similar::TextDiff;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SqlCheck {
    pub ok: bool,
    pub error: Option<String>,
    pub statement_types: Vec<String>,
    /// Human-readable reasons.
    pub destructive: Vec<String>,
    /// Re-rendered SQL used for diffs.
    pub normalized: Option<String>,
}

impl SqlCheck {
    pub fn is_destructive(&self) -> bool {
        !self.destructive.is_empty()
    }
}

const ALTER_DROP_SUBTYPES: [&str; 4] = [
    "AT_DropColumn",
    "AT_DropConstraint",
    "AT_DropNotNull",
    "AT_AlterColumnType",
];

/// Node class name as pglast prints it (`type(stmt).__name__`), e.g. `SelectStmt`.
pub fn node_name(n: &NodeEnum) -> String {
    let dbg = format!("{n:?}");
    dbg.split(['(', ' ', '{']).next().unwrap_or("").to_string()
}

fn destructive_reasons(n: &NodeEnum) -> Vec<String> {
    match n {
        NodeEnum::DropStmt(s) => {
            let kind = ObjectType::try_from(s.remove_type).map_or_else(
                |_| s.remove_type.to_string(),
                |t| t.as_str_name().replace("OBJECT_", ""),
            );
            vec![format!("DROP {kind}").trim().to_string()]
        }
        NodeEnum::TruncateStmt(_) => vec!["TRUNCATE".into()],
        NodeEnum::DeleteStmt(s) if s.where_clause.is_none() => {
            vec!["DELETE without WHERE (deletes every row)".into()]
        }
        NodeEnum::UpdateStmt(s) if s.where_clause.is_none() => {
            vec!["UPDATE without WHERE (rewrites every row)".into()]
        }
        NodeEnum::AlterTableStmt(s) => s
            .cmds
            .iter()
            .filter_map(|c| match c.node.as_ref() {
                Some(NodeEnum::AlterTableCmd(cmd)) => AlterTableType::try_from(cmd.subtype)
                    .ok()
                    .map(|t| t.as_str_name()),
                _ => None,
            })
            .filter(|sub| ALTER_DROP_SUBTYPES.contains(sub))
            .map(|sub| format!("ALTER TABLE {}", sub.replace("AT_", "")))
            .collect(),
        _ => vec![],
    }
}

/// Parse `sql`. Unparseable or empty SQL is `ok = false`, which blocks apply.
pub fn check_sql(sql: Option<&str>) -> SqlCheck {
    let fail = |e: String| SqlCheck {
        ok: false,
        error: Some(e),
        ..Default::default()
    };
    let Some(sql) = sql.filter(|s| !s.trim().is_empty()) else {
        return fail("empty SQL".into());
    };
    let parsed = match pg_query::parse(sql, 0) {
        Ok(p) => p,
        Err(e) => return fail(format!("parse error: {}", clean_error(&e.to_string()))),
    };
    let stmts: Vec<&NodeEnum> = parsed
        .protobuf
        .stmts
        .iter()
        .filter_map(|s| s.stmt.as_ref().and_then(|n| n.node.as_ref()))
        .collect();
    if stmts.is_empty() {
        return fail("no SQL statements (only comments?)".into());
    }
    let statement_types = stmts.iter().map(|n| node_name(n)).collect();
    let destructive = stmts.iter().flat_map(|n| destructive_reasons(n)).collect();
    let normalized = pg_query::deparse(&parsed.protobuf, Default::default())
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| Some(sql.trim().to_string()));
    SqlCheck {
        ok: true,
        error: None,
        statement_types,
        destructive,
        normalized,
    }
}

/// libpg_query reports `syntax error at or near "X"` plus a position; pglast appends `, at index N`.
fn clean_error(e: &str) -> String {
    let e = e.strip_prefix("Error parsing query: ").unwrap_or(e);
    e.strip_prefix("Invalid statement: ")
        .unwrap_or(e)
        .to_string()
}

/// Structural fingerprint of the statement (same hash libpg_query/pglast compute).
pub fn fingerprint(sql: &str) -> Option<String> {
    pg_query::fingerprint(sql, 0, 0).ok().map(|f| f.hex)
}

fn diff_text(sql: Option<&str>) -> Vec<String> {
    let Some(sql) = sql.filter(|s| !s.trim().is_empty()) else {
        return vec![];
    };
    let chk = check_sql(Some(sql));
    let text = match (&chk.ok, &chk.normalized) {
        (true, Some(n)) if !n.is_empty() => n.clone(),
        _ => sql.trim().to_string(),
    };
    text.lines().map(|l| l.trim_end().to_string()).collect()
}

/// Unified diff of current -> proposed SQL, both normalised so layout noise disappears. With no current
/// SQL every line shows as an addition.
pub fn render_diff(current: Option<&str>, proposed: &str, context: usize) -> String {
    let before = diff_text(current);
    let after = diff_text(Some(proposed));
    let nl = |v: &[String]| v.iter().map(|l| format!("{l}\n")).collect::<String>();
    let (a, b) = (nl(&before), nl(&after));
    let diff = TextDiff::from_lines(a.as_str(), b.as_str());
    let from = if before.is_empty() {
        "current (none)"
    } else {
        "current"
    };
    let mut out: Vec<String> = Vec::new();
    let groups = diff.grouped_ops(context);
    if groups.is_empty() {
        return "(no changes)".into();
    }
    out.push(format!("--- {from}"));
    out.push("+++ proposed".into());
    for g in groups {
        let (first, last) = (g.first().unwrap(), g.last().unwrap());
        let range = |start: usize, end: usize| {
            let len = end - start;
            match len {
                1 => format!("{}", start + 1),
                0 => format!("{start},0"),
                _ => format!("{},{len}", start + 1),
            }
        };
        out.push(format!(
            "@@ -{} +{} @@",
            range(first.old_range().start, last.old_range().end),
            range(first.new_range().start, last.new_range().end)
        ));
        for op in &g {
            for ch in diff.iter_changes(op) {
                let sign = match ch.tag() {
                    similar::ChangeTag::Equal => ' ',
                    similar::ChangeTag::Delete => '-',
                    similar::ChangeTag::Insert => '+',
                };
                out.push(format!("{sign}{}", ch.value().trim_end_matches('\n')));
            }
        }
    }
    out.join("\n")
}
