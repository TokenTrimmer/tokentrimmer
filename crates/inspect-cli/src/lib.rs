//! Lightweight offline TokenTrimmer Inspect engine (`tt-inspect`).
//!
//! Shared between the standalone `tt-inspect` binary (used in CI / GitHub
//! Actions without compiling the full gateway stack) and the unified `tt` CLI.

pub mod baseline;
pub mod budgets;
pub mod config;
pub mod cost_diff;
pub mod explain;
pub mod fix;
pub mod git_diff;
pub mod init;
pub mod lsp;
pub mod pricing;
pub mod review;
