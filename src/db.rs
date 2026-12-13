//! Blocking PostgreSQL access (replaces the SQLAlchemy `Database` wrapper) over `tokio-postgres`.
//!
//! Every statement is autocommitted unless run inside [`Db::with_tx`]. Timestamps travel as text with an
//! explicit `::timestamp` cast in SQL and NUMERICs as `::float8`, so no extra codec crates are needed.

use crate::ts::Ts;
use anyhow::{anyhow, Context, Result};
use std::future::Future;
use tokio::runtime::Runtime;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, NoTls, Row};

pub type Params<'a> = &'a [&'a (dyn ToSql + Sync)];

pub struct Db {
    rt: Runtime,
    client: Client,
}

/// `postgresql+psycopg2://...` (SQLAlchemy style) -> `postgresql://...`.
pub fn normalize_url(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let base = scheme.split('+').next().unwrap_or(scheme);
            let base = if base == "postgres" {
                "postgresql"
            } else {
                base
            };
            format!("{base}://{rest}")
        }
        None => url.to_string(),
    }
}

impl Db {
    pub fn connect(url: &str) -> Result<Db> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let cfg: tokio_postgres::Config =
            normalize_url(url).parse().context("invalid database URL")?;
        let (client, conn) = rt
            .block_on(cfg.connect(NoTls))
            .context("could not connect to PostgreSQL")?;
        rt.spawn(async move {
            let _ = conn.await;
        });
        Ok(Db { rt, client })
    }

    fn run<T>(
        &self,
        f: impl Future<Output = std::result::Result<T, tokio_postgres::Error>>,
    ) -> Result<T> {
        self.rt.block_on(f).map_err(|e| match e.as_db_error() {
            Some(d) => anyhow!("{}", d.message()),
            None => anyhow!("{e}"),
        })
    }

    pub fn query(&self, sql: &str, params: Params) -> Result<Vec<Row>> {
        self.run(self.client.query(sql, params))
    }

    pub fn execute(&self, sql: &str, params: Params) -> Result<u64> {
        self.run(self.client.execute(sql, params))
    }

    /// Run several statements separated by `;` (simple-query protocol; no parameters).
    pub fn batch(&self, sql: &str) -> Result<()> {
        self.run(self.client.batch_execute(sql))
    }

    /// One transaction: commit on `Ok`, roll back on `Err`.
    pub fn with_tx<T>(&self, f: impl FnOnce(&Db) -> Result<T>) -> Result<T> {
        self.batch("BEGIN")?;
        match f(self) {
            Ok(v) => {
                self.batch("COMMIT")?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// `qwen_dba` schema (idempotent). The script is sent whole, so `;` inside strings/comments is safe.
    pub fn init_schema(&self) -> Result<()> {
        self.batch(SCHEMA_SQL)
    }
}

pub const SCHEMA_SQL: &str = include_str!("../sql/001_create_schema.sql");

/// Text form Postgres expects for `$n::timestamp`.
pub fn ts_param(t: Ts) -> String {
    t.py_str()
}

pub fn parse_ts(s: &str) -> Result<Ts> {
    Ts::from_iso(s)
}

/// Optional `numeric::float8` column.
pub fn f(row: &Row, i: usize) -> Result<Option<f64>> {
    row.try_get::<_, Option<f64>>(i).map_err(Into::into)
}

pub fn text(row: &Row, i: usize) -> Result<Option<String>> {
    row.try_get::<_, Option<String>>(i).map_err(Into::into)
}
