//! promptseam: a calm, honest companion for coding agents.
//!
//! Primarily distributed as a CLI/TUI binary. The SemVer-stable v1 contract is the CLI
//! interface and the JSONL v1 event protocol (`PROTOCOL.md`); internal Rust modules are
//! exposed to support integration tests and custom tooling.

pub mod adapters;
pub mod app;
pub mod chain;
pub mod emit;
pub mod git;
pub mod protocol;
pub mod store;
pub mod ui;
