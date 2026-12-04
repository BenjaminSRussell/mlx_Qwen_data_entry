//! Query fingerprinting for workload analysis.
//!
//! A Rust port of `src/qwen_dba/profiler/fingerprint.py`. It normalizes SQL text
//! (case, literals, parameters, value lists, whitespace), produces a short
//! SHA-256 grouping key, classifies the statement type and extracts table names
//! with the same heuristics as the Python original.

use regex::{Captures, Regex};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

/// Statement keywords checked by [`QueryFingerprinter::query_type`], in order.
const QUERY_TYPES: [&str; 12] = [
    "SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "ALTER", "DROP", "TRUNCATE", "BEGIN",
    "COMMIT", "ROLLBACK", "WITH",
];

/// Names that look like table references but are SQL keywords.
const NON_TABLE_WORDS: [&str; 5] = ["SELECT", "WHERE", "SET", "VALUES", "LATERAL"];

/// Normalization switches, mirroring the Python constructor arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FingerprintOptions {
    pub normalize_literals: bool,
    pub normalize_whitespace: bool,
    pub case_insensitive: bool,
}

impl Default for FingerprintOptions {
    fn default() -> Self {
        Self {
            normalize_literals: true,
            normalize_whitespace: true,
            case_insensitive: true,
        }
    }
}

/// Fingerprints SQL queries by normalizing them.
#[derive(Debug, Clone, Copy, Default)]
pub struct QueryFingerprinter {
    options: FingerprintOptions,
}

struct Patterns {
    /// `/* , ... */` squashed IN-list markers (PostgreSQL 18 pg_stat_statements).
    list_marker: Regex,
    /// `$1`, `$2`, ... positional parameters.
    param: Regex,
    /// Single-quoted string literals, with `''` escapes.
    string_literal: Regex,
    /// Decimal numeric literals.
    decimal: Regex,
    /// Integer numeric literals.
    integer: Regex,
    /// Parenthesized groups, checked by [`is_value_list`].
    paren_group: Regex,
    /// Runs of whitespace.
    whitespace: Regex,
    /// `EXTRACT(...)` calls, scrubbed before table extraction.
    extract_call: Regex,
    /// Table reference patterns, in the same order as the Python source.
    table_refs: Vec<Regex>,
}

fn patterns() -> &'static Patterns {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let re = |pat: &str| Regex::new(pat).expect("fingerprint regex must compile");
        Patterns {
            list_marker: re(r"/\*\s*,\s*\.\.\.\s*\*/"),
            param: re(r"\$\d+\b"),
            string_literal: re(r"'([^']|'')*'"),
            decimal: re(r"\b\d+\.\d+\b"),
            integer: re(r"\b\d+\b"),
            paren_group: re(r"\(([^()]*)\)"),
            whitespace: re(r"\s+"),
            extract_call: re(r"(?i)\bEXTRACT\s*\([^)]*\)"),
            table_refs: [
                r#"(?i)\bFROM\s+("?[\w]+"?\.?\w*)"#,
                r#"(?i)\bJOIN\s+("?[\w]+"?\.?\w*)"#,
                r#"(?i)\bUPDATE\s+("?[\w]+"?\.?\w*)"#,
                r#"(?i)\bDELETE\s+FROM\s+("?[\w]+"?\.?\w*)"#,
                r#"(?i)\bINSERT\s+INTO\s+("?[\w]+"?\.?\w*)"#,
            ]
            .iter()
            .map(|p| re(p))
            .collect(),
        }
    })
}

/// True when a parenthesized group holds only `?`, commas and whitespace.
fn is_value_list(inner: &str) -> bool {
    inner
        .chars()
        .all(|c| c == '?' || c == ',' || c.is_whitespace())
}

impl QueryFingerprinter {
    /// Create a fingerprinter with explicit normalization options.
    pub fn new(options: FingerprintOptions) -> Self {
        Self { options }
    }

    /// Normalize a query into its fingerprint text.
    pub fn fingerprint(&self, query: &str) -> String {
        let p = patterns();
        let mut normalized = if self.options.case_insensitive {
            query.to_uppercase()
        } else {
            query.to_string()
        };

        if self.options.normalize_literals {
            normalized = p.list_marker.replace_all(&normalized, "").into_owned();
            normalized = p.param.replace_all(&normalized, "?").into_owned();
            normalized = p.string_literal.replace_all(&normalized, "?").into_owned();
            normalized = p.decimal.replace_all(&normalized, "?").into_owned();
            normalized = p.integer.replace_all(&normalized, "?").into_owned();
            // Collapse IN-lists and value tuples, but keep SELECT column lists.
            normalized = p
                .paren_group
                .replace_all(&normalized, |caps: &Captures| {
                    if is_value_list(&caps[1]) {
                        "(?)".to_string()
                    } else {
                        caps[0].to_string()
                    }
                })
                .into_owned();
        }

        if self.options.normalize_whitespace {
            normalized = p
                .whitespace
                .replace_all(&normalized, " ")
                .trim()
                .to_string();
        }

        normalized
    }

    /// First 16 hex characters of the SHA-256 of the fingerprint text.
    pub fn query_hash(&self, query: &str) -> String {
        let fingerprint = self.fingerprint(query);
        let digest = Sha256::digest(fingerprint.as_bytes());
        digest
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// Classify a statement by its leading keyword, or `"OTHER"`.
    pub fn query_type(&self, query: &str) -> &'static str {
        let upper = query.trim().to_uppercase();
        QUERY_TYPES
            .iter()
            .copied()
            .find(|kind| upper.starts_with(kind))
            .unwrap_or("OTHER")
    }

    /// Extract table names using the same heuristics as the Python version.
    /// Results keep first-seen order and contain no duplicates.
    pub fn extract_tables(&self, query: &str) -> Vec<String> {
        let p = patterns();
        let scrubbed = p.extract_call.replace_all(query, " ");
        let mut tables: Vec<String> = Vec::new();
        for table_ref in &p.table_refs {
            for caps in table_ref.captures_iter(&scrubbed) {
                let name = caps[1].trim();
                if NON_TABLE_WORDS.contains(&name.to_uppercase().as_str()) {
                    continue;
                }
                let table = name.trim_matches('"').to_string();
                if !tables.contains(&table) {
                    tables.push(table);
                }
            }
        }
        tables
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_fp() -> QueryFingerprinter {
        QueryFingerprinter::default()
    }

    #[test]
    fn keeps_identifiers_and_decimals_and_masks_strings() {
        let out =
            default_fp().fingerprint("SELECT \"Users\".id, 1.5 FROM \"Users\" WHERE name = 'x'");
        assert!(
            !out.contains("?.?"),
            "decimal must become a single ?: {out}"
        );
        assert!(!out.contains("1.5"), "decimal must be masked: {out}");
        assert!(out.contains("\"USERS\""), "quoted identifier kept: {out}");
        assert!(out.contains('?'), "string literal became ?: {out}");
    }

    #[test]
    fn masks_integer_and_string_literals() {
        let out = default_fp().fingerprint("SELECT * FROM t WHERE id = 42 AND name = 'bob'");
        assert_eq!(out, "SELECT * FROM T WHERE ID = ? AND NAME = ?");
    }

    #[test]
    fn handles_escaped_quotes_inside_strings() {
        let out = default_fp().fingerprint("SELECT 'it''s' FROM t");
        assert_eq!(out, "SELECT ? FROM T");
    }

    #[test]
    fn positional_parameters_match_literals() {
        let a = default_fp().fingerprint("SELECT x FROM t WHERE id = $1");
        let b = default_fp().fingerprint("SELECT x FROM t WHERE id = 7");
        assert_eq!(a, b);
        assert_eq!(a, "SELECT X FROM T WHERE ID = ?");
    }

    #[test]
    fn collapses_in_lists_and_value_tuples() {
        let out = default_fp().fingerprint("SELECT 1 FROM t WHERE id IN ($1, $2, $3)");
        assert_eq!(out, "SELECT ? FROM T WHERE ID IN (?)");
    }

    #[test]
    fn keeps_select_column_lists() {
        let out = default_fp().fingerprint("SELECT (a, b) FROM t");
        assert_eq!(out, "SELECT (A, B) FROM T");
    }

    #[test]
    fn strips_pg18_list_marker() {
        let out = default_fp().fingerprint("SELECT 1 WHERE id IN ($1 /*, ... */)");
        assert_eq!(out, "SELECT ? WHERE ID IN (?)");
    }

    #[test]
    fn whitespace_is_collapsed_and_trimmed() {
        let out = default_fp().fingerprint("  SELECT\n\t a\n  FROM   t  ");
        assert_eq!(out, "SELECT A FROM T");
    }

    #[test]
    fn options_disable_normalization() {
        let fp = QueryFingerprinter::new(FingerprintOptions {
            normalize_literals: false,
            normalize_whitespace: false,
            case_insensitive: false,
        });
        let query = "select  id from t where x = 5";
        assert_eq!(fp.fingerprint(query), query);
    }

    #[test]
    fn literal_only_difference_shares_hash() {
        let fp = default_fp();
        let h1 = fp.query_hash("SELECT * FROM users WHERE id = 1");
        let h2 = fp.query_hash("select * from USERS where id = 999");
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 16);
        assert!(h1
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn different_shapes_have_different_hashes() {
        let fp = default_fp();
        assert_ne!(
            fp.query_hash("SELECT a FROM t"),
            fp.query_hash("SELECT b FROM t")
        );
    }

    #[test]
    fn query_type_detects_leading_keyword() {
        let fp = default_fp();
        assert_eq!(fp.query_type("  select 1"), "SELECT");
        assert_eq!(
            fp.query_type("with x as (select 1) select * from x"),
            "WITH"
        );
        assert_eq!(fp.query_type("DELETE FROM t"), "DELETE");
        assert_eq!(fp.query_type("EXPLAIN SELECT 1"), "OTHER");
        assert_eq!(fp.query_type(""), "OTHER");
    }

    #[test]
    fn extract_tables_skips_extract_function() {
        let tables =
            default_fp().extract_tables("SELECT EXTRACT(YEAR FROM created_at) FROM events");
        assert_eq!(tables, vec!["events".to_string()]);
    }

    #[test]
    fn extract_tables_finds_joins_and_dml_targets() {
        let tables = default_fp()
            .extract_tables("SELECT o.id FROM orders o JOIN customers c ON c.id = o.cid");
        assert_eq!(tables, vec!["orders".to_string(), "customers".to_string()]);

        let dml = default_fp().extract_tables("INSERT INTO audit VALUES (1)");
        assert_eq!(dml, vec!["audit".to_string()]);

        let upd = default_fp().extract_tables("UPDATE accounts SET x = 1");
        assert_eq!(upd, vec!["accounts".to_string()]);
    }

    #[test]
    fn extract_tables_dedupes_in_first_seen_order() {
        let tables = default_fp().extract_tables("SELECT 1 FROM a JOIN b ON true JOIN a ON true");
        assert_eq!(tables, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn extract_tables_strips_quotes_from_names() {
        let tables = default_fp().extract_tables("SELECT 1 FROM \"Users\"");
        assert_eq!(tables, vec!["Users".to_string()]);
    }
}
