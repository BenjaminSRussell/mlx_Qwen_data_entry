//! Rust port of the pure logic of Qwen-DBA: log parsing, fingerprinting, workload aggregation,
//! prompt building, RAG/SLO evaluation and the stub architect.
pub mod aggregator;
pub mod architect;
pub mod db;
pub mod evaluators;
pub mod fingerprint;
pub mod models;
pub mod parsers;
pub mod pgss;
pub mod profiler;
pub mod prompt;
pub mod pyjson;
pub mod review;
pub mod sqlcheck;
pub mod store;
pub mod stub;
pub mod ts;
