//! Query fingerprinting (port of `profiler/fingerprint.py`).

use regex::Regex;
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

struct Res {
    list_comment: Regex,
    param: Regex,
    string_lit: Regex,
    decimal: Regex,
    integer: Regex,
    paren: Regex,
    only_placeholders: Regex,
    ws: Regex,
    extract_fn: Regex,
    table_pats: Vec<Regex>,
}

fn res() -> &'static Res {
    static R: OnceLock<Res> = OnceLock::new();
    R.get_or_init(|| Res {
        list_comment: Regex::new(r"/\*\s*,\s*\.\.\.\s*\*/").unwrap(),
        param: Regex::new(r"\$\d+\b").unwrap(),
        string_lit: Regex::new(r"'([^']|'')*'").unwrap(),
        decimal: Regex::new(r"\b\d+\.\d+\b").unwrap(),
        integer: Regex::new(r"\b\d+\b").unwrap(),
        paren: Regex::new(r"\(([^()]*)\)").unwrap(),
        only_placeholders: Regex::new(r"^[\s?,]*$").unwrap(),
        ws: Regex::new(r"\s+").unwrap(),
        extract_fn: Regex::new(r"(?i)\bEXTRACT\s*\([^)]*\)").unwrap(),
        table_pats: [
            r#"(?i)\bFROM\s+("?[\w]+"?\.?\w*)"#,
            r#"(?i)\bJOIN\s+("?[\w]+"?\.?\w*)"#,
            r#"(?i)\bUPDATE\s+("?[\w]+"?\.?\w*)"#,
            r#"(?i)\bDELETE\s+FROM\s+("?[\w]+"?\.?\w*)"#,
            r#"(?i)\bINSERT\s+INTO\s+("?[\w]+"?\.?\w*)"#,
        ]
        .iter()
        .map(|p| Regex::new(p).unwrap())
        .collect(),
    })
}

#[derive(Debug, Clone, Copy)]
pub struct QueryFingerprinter {
    pub normalize_literals: bool,
    pub normalize_whitespace: bool,
    pub case_insensitive: bool,
}

impl Default for QueryFingerprinter {
    fn default() -> Self {
        QueryFingerprinter {
            normalize_literals: true,
            normalize_whitespace: true,
            case_insensitive: true,
        }
    }
}

impl QueryFingerprinter {
    pub fn fingerprint(&self, query: &str) -> String {
        let r = res();
        let mut n = if self.case_insensitive {
            query.to_uppercase()
        } else {
            query.to_string()
        };
        if self.normalize_literals {
            n = r.list_comment.replace_all(&n, "").into_owned();
            n = r.param.replace_all(&n, "?").into_owned();
            n = r.string_lit.replace_all(&n, "?").into_owned();
            n = r.decimal.replace_all(&n, "?").into_owned();
            n = r.integer.replace_all(&n, "?").into_owned();
            n = r
                .paren
                .replace_all(&n, |c: &regex::Captures| {
                    if r.only_placeholders.is_match(&c[1]) {
                        "(?)".to_string()
                    } else {
                        c[0].to_string()
                    }
                })
                .into_owned();
        }
        if self.normalize_whitespace {
            n = r.ws.replace_all(&n, " ").trim().to_string();
        }
        n
    }

    /// First 16 hex chars of sha256 of the fingerprint.
    pub fn get_query_hash(&self, query: &str) -> String {
        let d = Sha256::digest(self.fingerprint(query).as_bytes());
        format!("{d:x}")[..16].to_string()
    }

    pub fn extract_query_type(&self, query: &str) -> String {
        let up = query.trim().to_uppercase();
        for t in [
            "SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "ALTER", "DROP", "TRUNCATE", "BEGIN",
            "COMMIT", "ROLLBACK", "WITH",
        ] {
            if up.starts_with(t) {
                return t.to_string();
            }
        }
        "OTHER".to_string()
    }

    pub fn extract_tables(&self, query: &str) -> Vec<String> {
        let r = res();
        let scrubbed = r.extract_fn.replace_all(query, " ");
        let mut out: Vec<String> = Vec::new();
        for pat in &r.table_pats {
            for m in pat.captures_iter(&scrubbed) {
                let name = m[1].trim();
                if ["SELECT", "WHERE", "SET", "VALUES", "LATERAL"]
                    .contains(&name.to_uppercase().as_str())
                {
                    continue;
                }
                let name = name.trim_matches('"').to_string();
                if !out.contains(&name) {
                    out.push(name);
                }
            }
        }
        out
    }
}
