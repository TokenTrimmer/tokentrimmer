//! `tt proxy` — local OpenAI/Anthropic-compatible listener.
//!
//! See `docs/superpowers/specs/2026-05-28-trackB-claude-code-codex-proxy-design.md`.

pub mod analyze;
pub mod canonicalize;
pub mod config;
pub mod env;
pub mod forward;
pub mod listener;
pub mod prefix_diff;
pub mod preview;
pub mod report;
pub mod routes;
pub mod run;
pub mod session;
pub mod status;
pub mod stream_observe;
pub mod tui;
