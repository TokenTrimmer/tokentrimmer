//! Ctrl-C banner + live coding-agent terminal HUD printed to stderr.

use std::io::{IsTerminal, Write};
use std::net::SocketAddr;
use std::path::Path;

use crate::proxy::config::{Config, Mode};
use crate::proxy::prefix_diff::explain_miss_cause;
use crate::proxy::session::Rollup;

const ANSI_RESET: &str = "\x1b[0m";
const ANSI_BOLD_CYAN: &str = "\x1b[1;36m";
const ANSI_GREEN: &str = "\x1b[32m";
const ANSI_YELLOW: &str = "\x1b[33m";
const ANSI_CYAN: &str = "\x1b[36m";
const ANSI_BOLD_RED: &str = "\x1b[1;31m";

const BUDGET_BAR_WIDTH: usize = 8;

/// Rendering configuration for the live proxy terminal HUD.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HudConfig {
    pub is_tty: bool,
    pub color: bool,
    pub session_budget_usd: Option<f64>,
    pub enforce_session_budget: bool,
    pub mode: Mode,
    pub show_prefix_diff: bool,
}

impl HudConfig {
    #[must_use]
    pub fn from_config(cfg: &Config) -> Self {
        let is_tty = std::io::stderr().is_terminal();
        let no_color = cfg.no_color || std::env::var_os("NO_COLOR").is_some();
        Self {
            is_tty,
            color: is_tty && !no_color,
            session_budget_usd: cfg.session_budget_usd,
            enforce_session_budget: cfg.enforce_session_budget,
            mode: cfg.mode,
            show_prefix_diff: cfg.show_prefix_diff,
        }
    }
}

fn paint(use_color: bool, code: &str, text: &str) -> String {
    if use_color {
        format!("{code}{text}{ANSI_RESET}")
    } else {
        text.to_owned()
    }
}

/// Format token counts compactly for the live HUD (`12.4k`, `1.2M`, `850`).
#[must_use]
pub fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn format_budget_bar(utilization: f64, is_tty: bool) -> String {
    let clamped = if utilization.is_finite() {
        utilization.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let filled = ((clamped * BUDGET_BAR_WIDTH as f64).round() as usize).min(BUDGET_BAR_WIDTH);
    let empty = BUDGET_BAR_WIDTH - filled;
    let (fill_ch, empty_ch) = if is_tty { ('█', '░') } else { ('#', '-') };
    let mut bar = String::with_capacity(BUDGET_BAR_WIDTH * 3 + 2);
    bar.push('[');
    for _ in 0..filled {
        bar.push(fill_ch);
    }
    for _ in 0..empty {
        bar.push(empty_ch);
    }
    bar.push(']');
    bar
}

fn format_request_delta_segment(r: &Rollup) -> String {
    if r.measured_request_deltas == 0 {
        "request delta unmeasured".to_owned()
    } else {
        let mut label = if r.total_signed_request_delta_usd < 0.0 {
            format!("est. regression ${:.4}", -r.total_signed_request_delta_usd)
        } else {
            format!(
                "est. request delta ${:.4}",
                r.total_signed_request_delta_usd
            )
        };
        if r.unmeasured_request_deltas > 0 {
            label.push_str(&format!(" · {} unmeasured", r.unmeasured_request_deltas));
        }
        label
    }
}

/// Format the legacy single-line live status: requests, signed request delta, hit rate.
fn format_live_line(r: &Rollup) -> String {
    let hit_rate = if r.requests > 0 {
        (r.cache_hits as f64) / (r.requests as f64) * 100.0
    } else {
        0.0
    };
    let request_delta = format_request_delta_segment(r);
    format!(
        "  tt · {} req · {} · {:.0}% cached",
        r.requests, request_delta, hit_rate
    )
}

/// Format the single-line coding-agent live HUD with spend, optional session
/// budget meter, and provider prompt-cache health.
///
/// Emits ZERO ANSI escape sequences when `!hud.is_tty || !hud.color`.
#[must_use]
pub fn format_hud_line(r: &Rollup, hud: HudConfig) -> String {
    let use_color = hud.is_tty && hud.color;
    let prefix = paint(use_color, ANSI_BOLD_CYAN, "tt proxy");

    let spend_segment = match hud.session_budget_usd.filter(|b| b.is_finite() && *b > 0.0) {
        Some(budget) => {
            let util = r.budget_utilization(budget).unwrap_or(0.0);
            let pct = util * 100.0;
            let rem = r.budget_remaining(budget).unwrap_or(0.0);
            let bar = format_budget_bar(util, hud.is_tty);
            let (color_code, status_suffix) = if util >= 1.0 {
                let cap_label = if hud.enforce_session_budget {
                    "CAP HIT"
                } else {
                    "OVER BUDGET"
                };
                if r.budget_rejections > 0 {
                    (
                        ANSI_BOLD_RED,
                        format!(" · {cap_label} · {} blocked", r.budget_rejections),
                    )
                } else {
                    (ANSI_BOLD_RED, format!(" · {cap_label}"))
                }
            } else if util >= 0.8 {
                (ANSI_YELLOW, " · WARN".to_owned())
            } else {
                (ANSI_GREEN, String::new())
            };
            let meter = format!(
                "spend ${:.4}/${budget:.2} {bar} {pct:.0}% (${rem:.2} left{status_suffix})",
                r.total_cost_usd
            );
            paint(use_color, color_code, &meter)
        }
        None => format!("spend ${:.4}", r.total_cost_usd),
    };

    let has_provider_cache = r.provider_cache_read_tokens > 0
        || r.provider_cache_write_tokens > 0
        || r.provider_cache_saved_usd > 0.0
        || r.thrash_write_surcharge_usd > 0.0;

    let tail_segment = if has_provider_cache {
        let ratio_pct = r.provider_cache_hit_ratio().unwrap_or(0.0) * 100.0;
        let read_compact = format_compact_tokens(r.provider_cache_read_tokens);
        let write_compact = format_compact_tokens(r.provider_cache_write_tokens);
        let badge = if r.last_provider_cache_status.as_deref() == Some("thrash")
            || r.provider_cache_thrash_events > 0
        {
            let count = r.provider_cache_thrash_events.max(1);
            paint(use_color, ANSI_BOLD_RED, &format!("THRASH ×{count}"))
        } else {
            match r.last_provider_cache_status.as_deref() {
                Some("hit") => paint(use_color, ANSI_GREEN, "HIT"),
                Some("hit-and-write") => paint(use_color, ANSI_GREEN, "HIT+W"),
                Some("write") => paint(use_color, ANSI_CYAN, "WRITE"),
                _ if r.provider_cache_read_tokens > 0 => paint(use_color, ANSI_GREEN, "HIT"),
                _ => paint(use_color, ANSI_CYAN, "WRITE"),
            }
        };
        let waste_suffix = if r.thrash_write_surcharge_usd > 0.0 {
            format!(" · waste ${:.4}", r.thrash_write_surcharge_usd)
        } else {
            String::new()
        };
        format!(
            "cache {ratio_pct:.0}% ({read_compact}r/{write_compact}w · saved ${:.4}{waste_suffix}) {badge}",
            r.provider_cache_saved_usd
        )
    } else {
        let hit_rate = if r.requests > 0 {
            (r.cache_hits as f64) / (r.requests as f64) * 100.0
        } else {
            0.0
        };
        format!(
            "{} · {hit_rate:.0}% cached",
            format_request_delta_segment(r)
        )
    };

    format!(
        "{prefix} · {} req · {spend_segment} · {tail_segment}",
        r.requests
    )
}

/// Format the optional value-free prefix-diff diagnostic line (and optional
/// redacted diff snippet when `--show-prefix-diff` is enabled) rendered beneath
/// the main live HUD line.
///
/// Emits ZERO ANSI escape sequences when `!hud.is_tty || !hud.color`.
#[must_use]
pub fn format_prefix_diff_block(r: &Rollup, hud: HudConfig) -> Option<String> {
    let summary = r.last_prefix_diff_summary.as_deref()?;
    let use_color = hud.is_tty && hud.color;
    let label = paint(use_color, ANSI_YELLOW, "prefix diff:");
    let mut lines = vec![format!("  ↳ {label} {summary}")];
    if hud.show_prefix_diff {
        if let Some(snippet) = r.last_prefix_diff_snippet.as_deref() {
            for snippet_line in snippet.lines() {
                let painted = if snippet_line.starts_with('-') {
                    paint(use_color, ANSI_BOLD_RED, snippet_line)
                } else if snippet_line.starts_with('+') {
                    paint(use_color, ANSI_GREEN, snippet_line)
                } else {
                    snippet_line.to_owned()
                };
                lines.push(format!("    {painted}"));
            }
        }
        let cause = r
            .last_cache_miss_cause
            .as_deref()
            .or_else(|| r.top_miss_cause().map(|(c, _)| c));
        if let Some(cause) = cause {
            let guidance = explain_miss_cause(cause);
            let fix_label = paint(use_color, ANSI_CYAN, "fix:");
            lines.push(format!("  ↳ {fix_label} {}", guidance.fix_action));
        }
    }
    Some(lines.join("\n"))
}

/// Format the exact wire string written to stderr for one live HUD refresh.
///
/// - TTY: `\r\x1b[2K{line}` (in-place overwrite, no scroll spam; appends a
///   newline-delimited prefix-diff diagnostic block beneath the HUD line when a
///   recent cache miss / thrash diagnostic is present)
/// - Non-TTY: `{line}\n` (plain newline-terminated log lines, zero `\r` or ANSI)
#[must_use]
pub fn format_live_hud_output(r: &Rollup, hud: HudConfig) -> String {
    let line = format_hud_line(r, hud);
    match format_prefix_diff_block(r, hud) {
        Some(diff_block) => {
            if hud.is_tty {
                let mut out = format!("\r\x1b[2K{line}\n");
                for diff_line in diff_block.lines() {
                    out.push_str(&format!("\x1b[2K{diff_line}\n"));
                }
                out
            } else {
                format!("{line}\n{diff_block}\n")
            }
        }
        None => {
            if hud.is_tty {
                format!("\r\x1b[2K{line}")
            } else {
                format!("{line}\n")
            }
        }
    }
}

/// Print/refresh the live coding-agent HUD on stderr.
pub fn print_live_hud(r: &Rollup, hud: HudConfig) {
    let out = format_live_hud_output(r, hud);
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(out.as_bytes());
    let _ = stderr.flush();
}

/// Format the concise startup banner printed when `tt proxy` starts listening.
#[must_use]
pub fn format_startup_banner(
    listen_addr: SocketAddr,
    cfg: &Config,
    log_path: &Path,
    hud: HudConfig,
) -> String {
    let use_color = hud.is_tty && hud.color;
    let title = paint(use_color, ANSI_BOLD_CYAN, "tt proxy");
    let budget_desc = match cfg.session_budget_usd.filter(|b| b.is_finite() && *b > 0.0) {
        Some(budget) => {
            let policy = if cfg.enforce_session_budget {
                "enforced"
            } else {
                "warn-only"
            };
            format!(" · budget ${budget:.2} ({policy})")
        }
        None => String::new(),
    };
    let canonicalize_desc = if cfg.canonicalize_tools {
        " · canonicalize-tools"
    } else {
        ""
    };
    let trace_line = match cfg.trace_out.as_deref() {
        Some(path) => format!("  trace out: {}\n", path.display()),
        None => String::new(),
    };
    format!(
        "{title} listening on http://{listen_addr} (mode: {}{budget_desc}{canonicalize_desc})\n  \
         routes: /v1/messages, /v1/chat/completions, /v1/responses, /v1beta/models (Claude Code + Codex CLI + Gemini CLI)\n  \
         ANTHROPIC_BASE_URL=http://{listen_addr}\n  \
         OPENAI_BASE_URL=http://{listen_addr}/v1\n  \
         GOOGLE_GEMINI_BASE_URL=http://{listen_addr}\n  \
         tip: eval \"$(tt proxy env)\" to point Claude Code, Codex, and Gemini CLI at this proxy\n  \
         session log: {}\n{trace_line}",
        cfg.mode,
        log_path.display()
    )
}

/// Print the startup banner to stderr.
pub fn print_startup_banner(
    listen_addr: SocketAddr,
    cfg: &Config,
    log_path: &Path,
    hud: HudConfig,
) {
    let banner = format_startup_banner(listen_addr, cfg, log_path, hud);
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(banner.as_bytes());
    let _ = stderr.flush();
}

fn format_signed_usd(value: f64) -> String {
    if value < 0.0 {
        format!("-${:.4}", -value)
    } else {
        format!("${value:.4}")
    }
}

fn format_usd(value: f64) -> String {
    format!("${value:.4}")
}

fn push_summary_row(out: &mut String, label: &str, value: impl std::fmt::Display) {
    let content = format!("  {label:<22}{value}");
    out.push_str(&format!("│{content:<56}│\n"));
}

fn request_delta_coverage_label(r: &Rollup) -> String {
    if r.measured_request_deltas == 0 {
        format!("not measured (0 / {} req)", r.requests)
    } else if r.unmeasured_request_deltas > 0 {
        format!(
            "partial: {} measured / {} req",
            r.measured_request_deltas, r.requests
        )
    } else {
        format!("complete: {} measured", r.measured_request_deltas)
    }
}

/// Legacy single-line live status printer retained for compatibility.
pub fn print_live_line(r: &Rollup) {
    // Trailing spaces clear any leftover chars from a longer previous line.
    eprint!("\r{}    ", format_live_line(r));
    let _ = std::io::stderr().flush();
}

/// Format the Ctrl-C / shutdown session summary box.
#[must_use]
pub fn format_summary(r: &Rollup, log_path: &Path, session_budget_usd: Option<f64>) -> String {
    let hit_rate = if r.requests > 0 {
        (r.cache_hits as f64) / (r.requests as f64) * 100.0
    } else {
        0.0
    };
    let mut out = String::new();
    out.push('\n');
    out.push_str("┌─ tokentrimmer session summary ─────────────────────────┐\n");
    push_summary_row(&mut out, "Requests:", r.requests);
    push_summary_row(&mut out, "Total cost:", format_usd(r.total_cost_usd));
    if let Some(budget) = session_budget_usd.filter(|b| b.is_finite() && *b > 0.0) {
        let pct = r.budget_utilization(budget).unwrap_or(0.0) * 100.0;
        let rem = r.budget_remaining(budget).unwrap_or(0.0);
        let status = if r.total_cost_usd >= budget {
            format!("${budget:.2} ({pct:.0}% · OVER BUDGET)")
        } else {
            format!("${budget:.2} ({pct:.0}% · ${rem:.2} left)")
        };
        push_summary_row(&mut out, "Session budget:", status);
    }
    if r.budget_rejections > 0 {
        push_summary_row(&mut out, "Budget rejections:", r.budget_rejections);
    }
    push_summary_row(
        &mut out,
        "Cached (L1+L2):",
        format!("{} ({hit_rate:.0}%)", r.cache_hits),
    );
    if r.provider_cache_read_tokens > 0
        || r.provider_cache_write_tokens > 0
        || r.provider_cache_saved_usd > 0.0
        || r.provider_cache_thrash_events > 0
        || r.thrash_write_surcharge_usd > 0.0
    {
        let ratio_pct = r.provider_cache_hit_ratio().unwrap_or(0.0) * 100.0;
        push_summary_row(
            &mut out,
            "Provider cache:",
            format!(
                "{}r / {}w ({ratio_pct:.0}%)",
                format_compact_tokens(r.provider_cache_read_tokens),
                format_compact_tokens(r.provider_cache_write_tokens),
            ),
        );
        push_summary_row(
            &mut out,
            "Provider cache saved:",
            format_usd(r.provider_cache_saved_usd),
        );
        push_summary_row(
            &mut out,
            "Cache thrash events:",
            r.provider_cache_thrash_events,
        );
        if r.thrash_write_surcharge_usd > 0.0 {
            push_summary_row(
                &mut out,
                "Thrash write waste:",
                format_usd(r.thrash_write_surcharge_usd),
            );
        }
    }
    if let Some((cause, count)) = r.top_miss_cause() {
        push_summary_row(&mut out, "Top miss cause:", format!("{cause} (×{count})"));
    }
    if r.canonicalized_requests > 0 {
        push_summary_row(
            &mut out,
            "Tools stabilized:",
            format!("{} req", r.canonicalized_requests),
        );
    }
    if r.measured_request_deltas == 0 {
        push_summary_row(&mut out, "Signed request delta:", "not measured");
        push_summary_row(&mut out, "Positive estimate:", "not measured");
        push_summary_row(&mut out, "Regression magnitude:", "not measured");
    } else if r.unmeasured_request_deltas > 0 {
        push_summary_row(
            &mut out,
            "Signed delta (subset):",
            format_signed_usd(r.total_signed_request_delta_usd),
        );
        push_summary_row(
            &mut out,
            "Positive (subset):",
            format_usd(r.total_positive_request_delta_usd),
        );
        push_summary_row(
            &mut out,
            "Regression (subset):",
            format_usd(r.total_regression_request_delta_usd),
        );
    } else {
        push_summary_row(
            &mut out,
            "Signed request delta:",
            format_signed_usd(r.total_signed_request_delta_usd),
        );
        push_summary_row(
            &mut out,
            "Positive estimate:",
            format_usd(r.total_positive_request_delta_usd),
        );
        push_summary_row(
            &mut out,
            "Regression magnitude:",
            format_usd(r.total_regression_request_delta_usd),
        );
    }
    push_summary_row(&mut out, "Delta coverage:", request_delta_coverage_label(r));
    push_summary_row(&mut out, "Delta unmeasured:", r.unmeasured_request_deltas);
    push_summary_row(
        &mut out,
        "Legacy saved (compat):",
        format_usd(r.total_savings_usd),
    );
    push_summary_row(
        &mut out,
        "Suggested savings:",
        format_usd(r.suggested_savings_usd),
    );
    out.push_str("│                                                        │\n");
    push_summary_row(&mut out, "Session log:", log_path.display());
    out.push_str("└────────────────────────────────────────────────────────┘\n");
    out.push_str(
        "  Gateway request delta = baseline − cost − provider-cache − cache-bust − summarizer tax.\n",
    );
    out.push_str(
        "  It excludes judge/shadow measurement taxes and provider-invoice reconciliation.\n",
    );
    out
}

pub fn print_summary(r: &Rollup, log_path: &Path, session_budget_usd: Option<f64>) {
    let summary = format_summary(r, log_path, session_budget_usd);
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(summary.as_bytes());
    let _ = stderr.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn hud(is_tty: bool, color: bool, budget: Option<f64>, enforce: bool) -> HudConfig {
        HudConfig {
            is_tty,
            color,
            session_budget_usd: budget,
            enforce_session_budget: enforce,
            mode: Mode::Gateway,
            show_prefix_diff: false,
        }
    }

    #[test]
    fn live_line_shows_signed_request_delta_and_hit_rate() {
        let r = Rollup {
            requests: 4,
            total_cost_usd: 0.0,
            cache_hits: 1,
            measured_request_deltas: 4,
            total_signed_request_delta_usd: 1.83,
            ..Default::default()
        };
        let line = format_live_line(&r);
        assert!(line.contains("4 req"), "line = {line}");
        assert!(line.contains("est. request delta $1.8300"), "line = {line}");
        assert!(line.contains("25% cached"), "line = {line}"); // 1/4
    }

    #[test]
    fn live_line_marks_regressions_and_partial_measurement() {
        let r = Rollup {
            requests: 3,
            measured_request_deltas: 1,
            unmeasured_request_deltas: 2,
            total_signed_request_delta_usd: -0.0042,
            total_regression_request_delta_usd: 0.0042,
            ..Default::default()
        };
        let line = format_live_line(&r);
        assert!(line.contains("est. regression $0.0042"), "line = {line}");
        assert!(line.contains("2 unmeasured"), "line = {line}");
    }

    #[test]
    fn hud_budget_bar_renders_ok_warn_and_exceeded_states() {
        let ok_rollup = Rollup {
            requests: 3,
            total_cost_usd: 1.25,
            ..Default::default()
        };
        let ok_line = format_hud_line(&ok_rollup, hud(true, true, Some(5.0), false));
        assert!(ok_line.contains("spend $1.2500/$5.00 [██░░░░░░] 25% ($3.75 left)"));
        assert!(
            ok_line.contains(ANSI_GREEN),
            "expected green ANSI: {ok_line}"
        );
        assert!(!ok_line.contains("WARN"));
        assert!(!ok_line.contains("OVER BUDGET"));

        let warn_rollup = Rollup {
            requests: 10,
            total_cost_usd: 4.25,
            ..Default::default()
        };
        let warn_line = format_hud_line(&warn_rollup, hud(true, true, Some(5.0), false));
        assert!(
            warn_line.contains("85% ($0.75 left · WARN)"),
            "line = {warn_line}"
        );
        assert!(
            warn_line.contains(ANSI_YELLOW),
            "expected yellow ANSI: {warn_line}"
        );

        let over_warn_only = Rollup {
            requests: 15,
            total_cost_usd: 5.20,
            ..Default::default()
        };
        let over_line = format_hud_line(&over_warn_only, hud(true, true, Some(5.0), false));
        assert!(
            over_line.contains("[████████] 104% ($0.00 left · OVER BUDGET)"),
            "line = {over_line}"
        );
        assert!(
            over_line.contains(ANSI_BOLD_RED),
            "expected bold red ANSI: {over_line}"
        );

        let cap_hit = Rollup {
            requests: 15,
            total_cost_usd: 5.00,
            budget_rejections: 2,
            ..Default::default()
        };
        let cap_line = format_hud_line(&cap_hit, hud(true, true, Some(5.0), true));
        assert!(
            cap_line.contains("100% ($0.00 left · CAP HIT · 2 blocked)"),
            "line = {cap_line}"
        );
    }

    #[test]
    fn hud_prompt_cache_shows_hits_writes_saved_and_thrash_badge() {
        let hit_rollup = Rollup {
            requests: 5,
            total_cost_usd: 0.08,
            provider_cache_read_tokens: 12_400,
            provider_cache_write_tokens: 850,
            provider_cache_hits: 4,
            provider_cache_saved_usd: 0.0335,
            last_provider_cache_status: Some("hit".into()),
            ..Default::default()
        };
        let hit_line = format_hud_line(&hit_rollup, hud(true, true, None, false));
        assert!(
            hit_line.contains("cache 94% (12.4kr/850w · saved $0.0335)"),
            "line = {hit_line}"
        );
        assert!(hit_line.contains("HIT"), "line = {hit_line}");

        let write_rollup = Rollup {
            requests: 1,
            total_cost_usd: 0.02,
            provider_cache_write_tokens: 4_000,
            provider_cache_writes: 1,
            last_provider_cache_status: Some("write".into()),
            ..Default::default()
        };
        let write_line = format_hud_line(&write_rollup, hud(true, true, None, false));
        assert!(
            write_line.contains("0% (0r/4.0kw · saved $0.0000)"),
            "line = {write_line}"
        );
        assert!(write_line.contains("WRITE"), "line = {write_line}");

        let thrash_rollup = Rollup {
            requests: 6,
            total_cost_usd: 0.30,
            provider_cache_read_tokens: 1_000,
            provider_cache_write_tokens: 4_000,
            provider_cache_thrash_events: 3,
            last_provider_cache_status: Some("thrash".into()),
            ..Default::default()
        };
        let thrash_line = format_hud_line(&thrash_rollup, hud(true, true, None, false));
        assert!(thrash_line.contains("THRASH ×3"), "line = {thrash_line}");
        assert!(thrash_line.contains(ANSI_BOLD_RED), "line = {thrash_line}");
    }

    #[test]
    fn hud_respects_no_color_and_non_tty_clean_output() {
        let r = Rollup {
            requests: 4,
            total_cost_usd: 4.50,
            provider_cache_read_tokens: 2_000,
            provider_cache_write_tokens: 8_000,
            provider_cache_thrash_events: 2,
            provider_cache_saved_usd: 0.0054,
            last_provider_cache_status: Some("thrash".into()),
            ..Default::default()
        };

        // TTY + color enabled emits ANSI escape sequences and in-place CR erase.
        let tty_color_out = format_live_hud_output(&r, hud(true, true, Some(5.0), false));
        assert!(tty_color_out.starts_with("\r\x1b[2K"));
        assert!(tty_color_out.contains("\x1b["));

        // TTY + --no-color emits ZERO ANSI sequences in format_hud_line.
        let no_color_line = format_hud_line(&r, hud(true, false, Some(5.0), false));
        assert!(
            !no_color_line.contains("\x1b["),
            "no_color_line = {no_color_line:?}"
        );

        // Non-TTY emits ZERO ANSI sequences regardless of hud.color, uses ASCII bar,
        // and emits plain newline without \r or \x1b[2K.
        let non_tty_line = format_hud_line(&r, hud(false, true, Some(5.0), false));
        assert!(
            !non_tty_line.contains("\x1b["),
            "non_tty_line = {non_tty_line:?}"
        );
        assert!(
            non_tty_line.contains("[#######-]"),
            "non_tty_line = {non_tty_line:?}"
        );
        let non_tty_out = format_live_hud_output(&r, hud(false, true, Some(5.0), false));
        assert!(
            !non_tty_out.contains("\x1b["),
            "non_tty_out = {non_tty_out:?}"
        );
        assert!(!non_tty_out.contains('\r'), "non_tty_out = {non_tty_out:?}");
        assert!(non_tty_out.ends_with('\n'), "non_tty_out = {non_tty_out:?}");
    }

    #[test]
    fn startup_banner_and_summary_include_budget_and_provider_cache_metrics() {
        let cfg = Config::build(
            31415,
            "127.0.0.1".parse().unwrap(),
            Mode::Bypass,
            None,
            false,
            false,
            None,
        )
        .with_session_budget_usd(Some(5.0))
        .with_enforce_session_budget(true);
        let banner = format_startup_banner(
            "127.0.0.1:31415".parse().unwrap(),
            &cfg,
            &PathBuf::from("/tmp/session.jsonl"),
            hud(false, false, Some(5.0), true),
        );
        assert!(banner.contains("http://127.0.0.1:31415"));
        assert!(banner.contains("mode: bypass"));
        assert!(banner.contains("budget $5.00 (enforced)"));
        assert!(
            banner.contains("/v1/messages, /v1/chat/completions, /v1/responses, /v1beta/models")
        );
        assert!(banner.contains("Claude Code + Codex CLI + Gemini CLI"));
        assert!(banner.contains("ANTHROPIC_BASE_URL=http://127.0.0.1:31415"));
        assert!(banner.contains("OPENAI_BASE_URL=http://127.0.0.1:31415/v1"));
        assert!(banner.contains("GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:31415"));
        assert!(banner.contains(
            r#"  tip: eval "$(tt proxy env)" to point Claude Code, Codex, and Gemini CLI at this proxy"#
        ));
        assert!(!banner.contains("\x1b["));

        let color_banner = format_startup_banner(
            "127.0.0.1:31415".parse().unwrap(),
            &cfg,
            &PathBuf::from("/tmp/session.jsonl"),
            hud(true, true, Some(5.0), true),
        );
        assert!(color_banner.contains(ANSI_BOLD_CYAN));
        assert!(color_banner.contains(
            r#"  tip: eval "$(tt proxy env)" to point Claude Code, Codex, and Gemini CLI at this proxy"#
        ));

        let r = Rollup {
            requests: 8,
            total_cost_usd: 2.50,
            provider_cache_read_tokens: 18_000,
            provider_cache_write_tokens: 2_000,
            provider_cache_thrash_events: 1,
            provider_cache_saved_usd: 0.045,
            budget_rejections: 2,
            ..Default::default()
        };
        let summary = format_summary(&r, &PathBuf::from("/tmp/session.jsonl"), Some(5.0));
        assert!(summary.contains("Session budget:"), "summary =\n{summary}");
        assert!(
            summary.contains("$5.00 (50% · $2.50 left)"),
            "summary =\n{summary}"
        );
        assert!(
            summary.contains("Budget rejections:"),
            "summary =\n{summary}"
        );
        assert!(summary.contains("Provider cache:"), "summary =\n{summary}");
        assert!(
            summary.contains("18.0kr / 2.0kw (90%)"),
            "summary =\n{summary}"
        );
        assert!(
            summary.contains("Provider cache saved:"),
            "summary =\n{summary}"
        );
        assert!(summary.contains("$0.0450"), "summary =\n{summary}");
        assert!(
            summary.contains("Cache thrash events:"),
            "summary =\n{summary}"
        );
    }

    #[test]
    fn hud_displays_prefix_diff_summary_and_gates_redacted_snippet_on_flag() {
        let r = Rollup {
            requests: 4,
            total_cost_usd: 0.42,
            provider_cache_read_tokens: 200,
            provider_cache_write_tokens: 4_000,
            provider_cache_thrash_events: 1,
            last_provider_cache_status: Some("thrash".into()),
            last_prefix_diff_summary: Some(
                "system diverged at byte 42 (volatile line changed)".into(),
            ),
            last_prefix_diff_snippet: Some(
                "- Current time: 2026-12-18T10:00:00Z\n+ Current time: 2026-12-18T10:01:00Z".into(),
            ),
            ..Default::default()
        };

        // Default (show_prefix_diff = false): shows value-free summary beneath thrash indicator, hides snippet.
        let mut cfg = hud(false, false, None, false);
        let default_out = format_live_hud_output(&r, cfg);
        assert!(default_out.contains("THRASH ×1"), "out = {default_out}");
        assert!(
            default_out.contains("prefix diff: system diverged at byte 42 (volatile line changed)"),
            "out = {default_out}"
        );
        assert!(
            !default_out.contains("Current time:"),
            "snippet must stay hidden without --show-prefix-diff: {default_out}"
        );
        assert!(
            !default_out.contains("\x1b["),
            "non-TTY must emit zero ANSI"
        );

        // Opt-in (--show-prefix-diff): renders compact redacted diff snippet beneath summary.
        cfg.show_prefix_diff = true;
        let diff_out = format_live_hud_output(&r, cfg);
        assert!(
            diff_out.contains("- Current time: 2026-12-18T10:00:00Z"),
            "out = {diff_out}"
        );
        assert!(
            diff_out.contains("+ Current time: 2026-12-18T10:01:00Z"),
            "out = {diff_out}"
        );
        assert!(!diff_out.contains("\x1b["), "non-TTY must emit zero ANSI");

        // TTY with color enabled emits ANSI codes cleanly.
        let mut tty_cfg = hud(true, true, None, false);
        tty_cfg.show_prefix_diff = true;
        let tty_out = format_live_hud_output(&r, tty_cfg);
        assert!(tty_out.starts_with("\r\x1b[2K"));
        assert!(tty_out.contains("prefix diff:"));
        assert!(tty_out.contains("- Current time: 2026-12-18T10:00:00Z"));
    }

    #[test]
    fn hud_and_summary_render_thrash_waste_only_when_nonzero() {
        let zero_waste = Rollup {
            requests: 4,
            total_cost_usd: 0.25,
            provider_cache_read_tokens: 9_000,
            provider_cache_write_tokens: 1_000,
            provider_cache_saved_usd: 0.0243,
            thrash_write_surcharge_usd: 0.0,
            last_provider_cache_status: Some("hit-and-write".into()),
            ..Default::default()
        };
        let zero_hud = format_hud_line(&zero_waste, hud(false, false, None, false));
        assert!(
            zero_hud.contains("cache 90% (9.0kr/1.0kw · saved $0.0243) HIT+W"),
            "hud = {zero_hud}"
        );
        assert!(
            !zero_hud.contains("waste"),
            "zero waste must not alter HUD output: {zero_hud}"
        );
        let zero_summary = format_summary(&zero_waste, &PathBuf::from("/tmp/s.jsonl"), None);
        assert!(
            !zero_summary.contains("Thrash write waste:"),
            "zero waste must not emit Thrash write waste row:\n{zero_summary}"
        );

        let with_waste = Rollup {
            requests: 6,
            total_cost_usd: 1.14,
            provider_cache_read_tokens: 1_800,
            provider_cache_write_tokens: 8_200,
            provider_cache_thrash_events: 3,
            provider_cache_saved_usd: 0.0054,
            thrash_write_surcharge_usd: 0.0912,
            last_provider_cache_status: Some("thrash".into()),
            ..Default::default()
        };
        let waste_hud = format_hud_line(&with_waste, hud(false, false, None, false));
        assert!(
            waste_hud.contains("cache 18% (1.8kr/8.2kw · saved $0.0054 · waste $0.0912) THRASH ×3"),
            "hud = {waste_hud}"
        );
        let waste_summary = format_summary(&with_waste, &PathBuf::from("/tmp/s.jsonl"), None);
        assert!(
            waste_summary.contains("Thrash write waste:"),
            "summary =\n{waste_summary}"
        );
        assert!(
            waste_summary.contains("$0.0912"),
            "summary =\n{waste_summary}"
        );
    }

    #[test]
    fn prefix_diff_block_appends_fix_action_when_enabled_with_ansi_and_plain_modes() {
        use std::collections::BTreeMap;

        let guidance = explain_miss_cause("system_volatile_line");
        let r = Rollup {
            requests: 2,
            total_cost_usd: 0.20,
            provider_cache_read_tokens: 100,
            provider_cache_write_tokens: 3_500,
            provider_cache_thrash_events: 1,
            last_provider_cache_status: Some("thrash".into()),
            last_cache_miss_cause: Some("system_volatile_line".into()),
            last_prefix_diff_summary: Some(
                "system diverged at byte 42 (volatile line changed)".into(),
            ),
            last_prefix_diff_snippet: Some(
                "- Current time: 2026-12-18T10:00:00Z\n+ Current time: 2026-12-18T10:01:00Z".into(),
            ),
            ..Default::default()
        };

        // 1. Default (show_prefix_diff = false): preserves non-prefix-diff HUD output without fix line.
        let mut plain_cfg = hud(false, false, None, false);
        let default_block = format_prefix_diff_block(&r, plain_cfg).unwrap();
        assert!(
            !default_block.contains("fix:"),
            "fix line must stay hidden without --show-prefix-diff: {default_block}"
        );
        assert!(!default_block.contains("\x1b["));

        // 2. Plain non-TTY with --show-prefix-diff: exact plain fix line and ZERO ANSI.
        plain_cfg.show_prefix_diff = true;
        let plain_block = format_prefix_diff_block(&r, plain_cfg).unwrap();
        assert!(
            plain_block.contains(&format!("  ↳ fix: {}", guidance.fix_action)),
            "plain_block = {plain_block}"
        );
        assert!(
            !plain_block.contains("\x1b["),
            "non-TTY must emit zero ANSI: {plain_block:?}"
        );

        // 3. TTY with --no-color (color = false): ZERO ANSI even when is_tty = true.
        let mut no_color_tty = hud(true, false, None, false);
        no_color_tty.show_prefix_diff = true;
        let no_color_block = format_prefix_diff_block(&r, no_color_tty).unwrap();
        assert!(
            no_color_block.contains(&format!("  ↳ fix: {}", guidance.fix_action)),
            "no_color_block = {no_color_block}"
        );
        assert!(
            !no_color_block.contains("\x1b["),
            "--no-color TTY must emit zero ANSI: {no_color_block:?}"
        );

        // 4. TTY with color enabled: ANSI-colored fix label with clean reset.
        let mut color_tty = hud(true, true, None, false);
        color_tty.show_prefix_diff = true;
        let color_block = format_prefix_diff_block(&r, color_tty).unwrap();
        assert!(
            color_block.contains(&format!(
                "  ↳ {ANSI_CYAN}fix:{ANSI_RESET} {}",
                guidance.fix_action
            )),
            "color_block = {color_block:?}"
        );

        // 5. Fallback to top_miss_cause when only cache_miss_cause_counts is populated.
        let mut counts = BTreeMap::new();
        counts.insert("tools_reordered".to_owned(), 2);
        let fallback_rollup = Rollup {
            cache_miss_cause_counts: counts,
            last_prefix_diff_summary: Some(
                "tools diverged at byte 12 (tool definitions reordered)".into(),
            ),
            ..Default::default()
        };
        let fallback_block = format_prefix_diff_block(&fallback_rollup, plain_cfg).unwrap();
        assert!(
            fallback_block.contains(&format!(
                "  ↳ fix: {}",
                explain_miss_cause("tools_reordered").fix_action
            )),
            "fallback_block = {fallback_block}"
        );
    }

    #[test]
    fn summary_shows_top_miss_cause_and_stabilized_tools_only_when_present() {
        use std::collections::BTreeMap;

        let empty = Rollup::default();
        let empty_summary = format_summary(&empty, &PathBuf::from("/tmp/s.jsonl"), None);
        assert!(!empty_summary.contains("Top miss cause:"));
        assert!(!empty_summary.contains("Tools stabilized:"));

        let mut causes = BTreeMap::new();
        causes.insert("tools_reordered".to_owned(), 3);
        let active = Rollup {
            requests: 5,
            total_cost_usd: 0.42,
            cache_miss_cause_counts: causes,
            canonicalized_requests: 4,
            ..Default::default()
        };
        let summary = format_summary(&active, &PathBuf::from("/tmp/s.jsonl"), None);
        assert!(
            summary.contains("Top miss cause:") && summary.contains("tools_reordered (×3)"),
            "summary =\n{summary}"
        );
        assert!(
            summary.contains("Tools stabilized:") && summary.contains("4 req"),
            "summary =\n{summary}"
        );
    }
}
