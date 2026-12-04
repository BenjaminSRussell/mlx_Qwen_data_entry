# Rust Migration Plan

## Current stack

Qwen-DBA is a Python 3 package (`src/qwen_dba/`, about 5,400 lines of Python including tests) that:

- profiles PostgreSQL workloads (`pg_stat_statements` snapshots, PostgreSQL log files, JSON and application logs),
- normalizes and groups SQL with regular expressions and SHA-256 hashes,
- stores results in PostgreSQL (`sql/001_create_schema.sql`, `docker-compose.yml`),
- runs an eval harness and a review queue for proposed writes,
- generates recommendations with Qwen models on Apple MLX (`architect/`).

Configuration comes from `config.yaml` and `.env`, the CLI is `qwen-dba` (`src/qwen_dba/cli.py`), and tests use pytest.

## What converts to Rust, and why

| Component | Python location | Rust candidate | Why |
|---|---|---|---|
| Query fingerprinting | `profiler/fingerprint.py` | Yes, **Phase 1 (this branch)** | Pure, CPU-bound string work run on every log line and every stat row. No I/O, so it is easy to port and test against the original. |
| Log parsers | `profiler/parsers.py` | Yes, Phase 2 | Line-oriented streaming parsing of large log files; `regex` plus `serde_json` are a natural fit. |
| Stat aggregation | `profiler/aggregator.py`, `pg_stat_statements.py` | Yes, Phase 2 | Group-by and percentile math over large row sets. |
| SQL review checks | `review/sqlcheck.py` | Yes, Phase 3 | Rule-based SQL inspection, a good fit for `sqlparser`. |
| Config and models | `common/config.py`, `common/models.py` | Yes, Phase 3 | `serde` with typed structs replaces pydantic-style validation. |
| CLI | `cli.py` | Yes, Phase 4 | `clap` gives the same subcommands with typed arguments. |
| PostgreSQL access | `common/database.py`, `profiler/profiler.py` | Yes, Phase 4 | `tokio-postgres` or `sqlx`; the connection pool and async I/O suit Rust well. |

## What stays, and why

- **Qwen model inference (`architect/model.py`, `architect/architect.py`).** The models run on Apple MLX, and the MLX bindings are Python-first. Rust can call into them later through a subprocess or an HTTP model server, but rewriting inference in Rust would not pay off in this migration. Keep this in Python.
- **Prompt construction (`architect/prompt_builder.py`).** It is tightly coupled to the model's prompt format and changes often. Keep it in Python until the model interface is settled.
- **The SQL schema and `docker-compose.yml`.** These are language-neutral and stay unchanged.
- **Test fixtures and `examples/`.** These stay as shared inputs for both languages.

## Phase 1 (this branch): query fingerprinting crate

The crate lives in `rust/` and is additive. No Python file is changed except for a `target/` entry added to `.gitignore`.

- Crate: `qwen_dba_fingerprint` (`rust/Cargo.toml`, `rust/src/lib.rs`).
- Port of `QueryFingerprinter`: `fingerprint`, `query_hash`, `query_type`, `extract_tables`, with the same options as the Python constructor.
- Crates: `regex` for pattern matching (none of the Python patterns need look-around or backreferences, so the `regex` crate covers them), `sha2` for the SHA-256 grouping key.
- Regex patterns are compiled once through `OnceLock`.
- Tests: 16 unit tests in `rust/src/lib.rs`, mirroring the Python tests in `tests/test_parser_fingerprint.py` and covering literal masking, parameter normalization, IN-list collapsing, SELECT column lists, whitespace handling, hash stability, and table extraction.
- Parity check: outputs for 14 sample queries were compared against the Python implementation (fingerprint text, hash, query type, and table lists). All matched, apart from list quote style in a printout.

## Build and test

```bash
cd rust
cargo build
cargo test        # 16 unit tests
cargo fmt --check
cargo clippy --all-targets
```

The Python test suite is unchanged; run it with `pytest` from the repo root (not re-run as part of this Phase 1 branch).

## Later phases

- **Phase 2:** port the log parsers (`parsers.py`) and aggregation (`aggregator.py`, `pg_stat_statements.py`) to Rust. Add a parity test that runs the same fixture logs (`examples/sample_postgres_log.txt`) through both implementations.
- **Phase 3:** port SQL review checks (`review/sqlcheck.py`) to `sqlparser`, and config and models to `serde` structs.
- **Phase 4:** port the CLI with `clap` and PostgreSQL access with `tokio-postgres` or `sqlx`. Then retire the Python entry point, keeping the MLX architect as a callable module or service.

## Risks

- **Regex semantics.** Python's `re` and the Rust `regex` crate differ in a few details: Python supports look-around and backreferences, and the crate does not. The current patterns avoid both, but any future pattern that needs them must be rewritten. Unicode handling of `\w`, `\d` and `\s` is close but not identical for exotic characters.
- **Log formats.** The parsers accept malformed or multi-line input leniently. A Rust port must match that leniency, or it will drop rows that the Python version keeps. Phase 2 needs fixture-based parity tests before the Python path is removed.
- **Timezone handling.** The PostgreSQL parser preserves non-UTC timezone labels as a SQL comment. Keep that behavior when porting, and test it.
- **Split stack.** Keeping MLX inference in Python means two runtimes. Packaging and CI need to build both.
- **Hash compatibility.** Stored `query_fingerprint` values in existing databases were produced by the Python hash. The Rust hash must match byte for byte, which the parity check covers for the sample queries.
