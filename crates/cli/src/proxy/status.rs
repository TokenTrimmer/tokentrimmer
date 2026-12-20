//! `tt proxy status` — live loopback status probe and compact statusline
//! formatter for Claude Code `statusLine`, tmux, Starship, and shell prompts.

use std::net::IpAddr;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::ValueEnum;

use crate::proxy::session::ProxyStatusSnapshot;

/// Default host probed by `tt proxy status`.
pub const DEFAULT_STATUS_HOST: &str = "127.0.0.1";

/// Default port probed by `tt proxy status` (matching `tt proxy --port`).
pub const DEFAULT_STATUS_PORT: u16 = 31415;

/// Strict upper bound on loopback status probes so shell prompts / `statusLine`
/// hooks and `tt doctor` never stall when `tt proxy` is offline.
pub const STATUS_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// Maximum response payload accepted from `/__tt/status`.
const MAX_STATUS_RESPONSE_BYTES: usize = 64 * 1024;

/// Output format for `tt proxy status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum StatusFormat {
    /// Compact, ANSI-free single line suitable for Claude Code `statusLine`,
    /// tmux, Starship, or zsh prompts.
    Statusline,
    /// Structured JSON (`ProxyStatusSnapshot` when live, `{"running":false}`
    /// when offline).
    Json,
}

/// Return `true` only when `host` resolves lexically to a loopback address:
/// `"localhost"`, `"127.0.0.1"`, `"::1"`, `"[::1]"`, or any parsed
/// [`IpAddr::is_loopback`]. Rejects hostnames, remote IPs, and URL syntax.
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let literal = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    literal.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub(crate) fn format_url_host(host: &str) -> String {
    let trimmed = host.trim();
    if trimmed.eq_ignore_ascii_case("localhost") {
        return "localhost".to_owned();
    }
    let literal = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    match literal.parse::<IpAddr>() {
        Ok(IpAddr::V6(v6)) => format!("[{v6}]"),
        Ok(IpAddr::V4(v4)) => v4.to_string(),
        Err(_) => trimmed.to_owned(),
    }
}

fn nonneg_finite(v: f64) -> f64 {
    if v.is_finite() && v > 0.0 {
        v
    } else {
        0.0
    }
}

fn sanitize_inline_token(raw: &str) -> Option<String> {
    let clean: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

/// Render a compact, ANSI-free, strictly single-line status summary from a
/// live [`ProxyStatusSnapshot`] for Claude Code `statusLine`, tmux, Starship,
/// and zsh prompts.
#[must_use]
pub fn format_statusline(snapshot: &ProxyStatusSnapshot) -> String {
    if !snapshot.running {
        return "tt: off".to_owned();
    }

    let cost = nonneg_finite(snapshot.total_cost_usd);
    let budget = snapshot
        .session_budget_usd
        .filter(|b| b.is_finite() && *b > 0.0);

    if snapshot.requests == 0 {
        return match budget {
            Some(b) => format!("tt ${cost:.2}/${b:.2} · ready"),
            None => format!("tt ${cost:.2} · ready"),
        };
    }

    let spend_part = match budget {
        Some(b) => {
            let pct = snapshot
                .budget_utilization_pct
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or_else(|| (cost / b) * 100.0);
            format!("tt ${cost:.2}/${b:.2} ({pct:.0}%)")
        }
        None => format!("tt ${cost:.2}"),
    };

    let is_thrashing = snapshot.thrash_events > 0
        || snapshot.last_provider_cache_status.as_deref() == Some("thrash");
    let hit_ratio = snapshot
        .provider_cache_hit_ratio
        .filter(|r| r.is_finite() && *r >= 0.0)
        .map(|r| r.clamp(0.0, 1.0));
    let saved = nonneg_finite(snapshot.provider_cache_saved_usd);
    let waste = nonneg_finite(snapshot.thrash_write_surcharge_usd);

    let mut parts = vec![spend_part];

    if is_thrashing {
        if let Some(ratio) = hit_ratio {
            parts.push(format!("cache {:.0}%", ratio * 100.0));
        }
        let count = snapshot.thrash_events.max(1);
        let cause = snapshot
            .top_miss_cause
            .as_deref()
            .and_then(sanitize_inline_token);
        let thrash_part = match (waste > 0.0, cause) {
            (true, Some(cause)) => format!("THRASH×{count} (-${waste:.2}, {cause})"),
            (true, None) => format!("THRASH×{count} (-${waste:.2})"),
            (false, Some(cause)) => format!("THRASH×{count} ({cause})"),
            (false, None) => format!("THRASH×{count}"),
        };
        parts.push(thrash_part);
    } else if let Some(ratio) = hit_ratio {
        let pct = ratio * 100.0;
        if saved > 0.0 {
            parts.push(format!("cache {pct:.0}% (+${saved:.2})"));
        } else if waste > 0.0 {
            parts.push(format!("cache {pct:.0}% (-${waste:.2})"));
        } else {
            parts.push(format!("cache {pct:.0}%"));
        }
    } else {
        parts.push(format!("{} req", snapshot.requests));
    }

    if snapshot.budget_rejections > 0 {
        if snapshot.budget_rejections == 1 {
            parts.push("CAP".to_owned());
        } else {
            parts.push(format!("CAP×{}", snapshot.budget_rejections));
        }
    }

    parts.join(" · ")
}

/// Probe `GET http://{host}:{port}/__tt/status` on a loopback address with a
/// 250ms timeout and `no_proxy()`.
///
/// - Rejects any non-loopback `host` with an error (SSRF prevention).
/// - Returns `Ok(Some(snapshot))` on HTTP 200 with valid [`ProxyStatusSnapshot`] JSON.
/// - Returns `Ok(None)` gracefully on connection refused, timeout, non-200
///   status, oversized body, or non-TokenTrimmer JSON/HTML responses.
pub async fn fetch_status(host: &str, port: u16) -> Result<Option<ProxyStatusSnapshot>> {
    if !is_loopback_host(host) {
        bail!(
            "refusing to probe non-loopback proxy status host '{host}' (status endpoint is loopback-only)"
        );
    }

    let client = reqwest::Client::builder()
        .timeout(STATUS_PROBE_TIMEOUT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("build loopback status HTTP client")?;

    let formatted_host = format_url_host(host);
    let url = format!("http://{formatted_host}:{port}/__tt/status");

    let resp = match client.get(&url).send().await {
        Ok(resp) => resp,
        Err(_) => return Ok(None),
    };
    if resp.status() != reqwest::StatusCode::OK {
        return Ok(None);
    }
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_STATUS_RESPONSE_BYTES as u64)
    {
        return Ok(None);
    }
    let bytes = match resp.bytes().await {
        Ok(bytes) if bytes.len() <= MAX_STATUS_RESPONSE_BYTES => bytes,
        _ => return Ok(None),
    };
    match serde_json::from_slice::<ProxyStatusSnapshot>(&bytes) {
        Ok(snapshot) => Ok(Some(snapshot)),
        Err(_) => Ok(None),
    }
}

/// Format an optional live [`ProxyStatusSnapshot`] in the requested [`StatusFormat`].
pub fn format_status_output(
    snapshot: Option<&ProxyStatusSnapshot>,
    format: StatusFormat,
) -> Result<String> {
    match (snapshot, format) {
        (Some(snap), StatusFormat::Statusline) => Ok(format_statusline(snap)),
        (None, StatusFormat::Statusline) => Ok("tt: off".to_owned()),
        (Some(snap), StatusFormat::Json) => {
            serde_json::to_string(snap).context("serialize proxy status snapshot")
        }
        (None, StatusFormat::Json) => Ok(r#"{"running":false}"#.to_owned()),
    }
}

/// Query a local loopback `tt proxy` and print the formatted statusline or JSON
/// to stdout. Exits `Ok(())` cleanly whether the proxy is online or offline.
pub async fn run_status(host: &str, port: u16, format: StatusFormat) -> Result<()> {
    let snapshot = fetch_status(host, port).await?;
    let line = format_status_output(snapshot.as_ref(), format)?;
    println!("{line}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::config::{Config, Mode};
    use crate::proxy::listener::build_router;
    use crate::proxy::prefix_diff::PrefixTracker;
    use crate::proxy::routes::anthropic::AppState;
    use crate::proxy::session::{LogLine, RequestDeltaEstimate, SessionLog};
    use httpmock::prelude::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::{Arc, Mutex};

    fn sample_snapshot() -> ProxyStatusSnapshot {
        ProxyStatusSnapshot {
            running: true,
            mode: "bypass".into(),
            uptime_secs: 42,
            requests: 5,
            total_cost_usd: 0.42,
            session_budget_usd: None,
            budget_utilization_pct: None,
            budget_remaining_usd: None,
            budget_rejections: 0,
            provider_cache_read_tokens: 9_100,
            provider_cache_write_tokens: 900,
            provider_cache_hit_ratio: Some(0.91),
            provider_cache_saved_usd: 0.18,
            thrash_events: 0,
            thrash_write_surcharge_usd: 0.0,
            last_provider_cache_status: Some("hit-and-write".into()),
            last_model: Some("claude-sonnet-4-6".into()),
            top_miss_cause: None,
            last_prefix_diff_summary: None,
            canonicalized_requests: 0,
        }
    }

    #[test]
    fn status_format_value_enum_parses_cli_slugs() {
        assert_eq!(
            StatusFormat::from_str("statusline", true),
            Ok(StatusFormat::Statusline)
        );
        assert_eq!(StatusFormat::from_str("json", true), Ok(StatusFormat::Json));
        assert!(StatusFormat::from_str("yaml", true).is_err());
    }

    #[test]
    fn is_loopback_host_accepts_loopback_and_rejects_remote_or_malformed() {
        for valid in [
            "localhost",
            "LOCALHOST",
            " 127.0.0.1 ",
            "127.0.0.1",
            "127.0.0.2",
            "::1",
            "[::1]",
        ] {
            assert!(is_loopback_host(valid), "{valid:?} must be loopback");
        }
        for invalid in [
            "",
            "   ",
            "0.0.0.0",
            "::",
            "192.168.1.10",
            "169.254.169.254",
            "example.com",
            "localhost.evil.com",
            "127.0.0.1@evil.com",
            "http://127.0.0.1",
            "[localhost]",
        ] {
            assert!(!is_loopback_host(invalid), "{invalid:?} must be rejected");
        }
    }

    #[test]
    fn format_statusline_matches_all_canonical_shapes_without_ansi_or_newlines() {
        // 1. No budget, healthy
        let healthy = sample_snapshot();
        let line1 = format_statusline(&healthy);
        assert_eq!(line1, "tt $0.42 · cache 91% (+$0.18)");

        // 2. With budget, healthy
        let mut budgeted = sample_snapshot();
        budgeted.session_budget_usd = Some(5.0);
        budgeted.budget_utilization_pct = Some(8.4);
        budgeted.budget_remaining_usd = Some(4.58);
        let line2 = format_statusline(&budgeted);
        assert_eq!(line2, "tt $0.42/$5.00 (8%) · cache 91% (+$0.18)");

        // 3. With thrash + surcharge + top miss cause
        let mut thrash = sample_snapshot();
        thrash.requests = 8;
        thrash.total_cost_usd = 1.14;
        thrash.session_budget_usd = Some(5.0);
        thrash.budget_utilization_pct = Some(22.8);
        thrash.budget_remaining_usd = Some(3.86);
        thrash.provider_cache_hit_ratio = Some(0.18);
        thrash.provider_cache_saved_usd = 0.0;
        thrash.thrash_events = 3;
        thrash.thrash_write_surcharge_usd = 0.09;
        thrash.last_provider_cache_status = Some("thrash".into());
        thrash.top_miss_cause = Some("system_volatile_line".into());
        let line3 = format_statusline(&thrash);
        assert_eq!(
            line3,
            "tt $1.14/$5.00 (23%) · cache 18% · THRASH×3 (-$0.09, system_volatile_line)"
        );

        // 4. Ready (0 requests yet), without and with budget
        let mut ready = sample_snapshot();
        ready.requests = 0;
        ready.total_cost_usd = 0.0;
        ready.provider_cache_hit_ratio = None;
        ready.provider_cache_saved_usd = 0.0;
        assert_eq!(format_statusline(&ready), "tt $0.00 · ready");

        ready.session_budget_usd = Some(5.0);
        assert_eq!(format_statusline(&ready), "tt $0.00/$5.00 · ready");

        // 5. Offline formatting in both modes
        assert_eq!(
            format_status_output(None, StatusFormat::Statusline).unwrap(),
            "tt: off"
        );
        assert_eq!(
            format_status_output(None, StatusFormat::Json).unwrap(),
            r#"{"running":false}"#
        );

        // Zero ANSI / zero newlines across every rendered line.
        for line in [&line1, &line2, &line3] {
            assert!(!line.contains('\x1b'), "ANSI found in {line:?}");
            assert!(!line.contains('\n'), "newline found in {line:?}");
            assert!(!line.contains('\r'), "CR found in {line:?}");
        }
    }

    #[tokio::test]
    async fn fetch_status_rejects_non_loopback_host_without_network() {
        let err = fetch_status("192.168.1.50", 31415)
            .await
            .expect_err("non-loopback host must be rejected");
        assert!(err.to_string().contains("loopback-only"), "err = {err}");

        let err2 = fetch_status("example.com", 31415)
            .await
            .expect_err("remote hostname must be rejected");
        assert!(err2.to_string().contains("loopback-only"), "err = {err2}");
    }

    #[tokio::test]
    async fn fetch_status_returns_none_gracefully_when_offline_or_non_tt_listener() {
        // Bind and drop an ephemeral port so nothing is listening.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);
        assert_eq!(fetch_status("127.0.0.1", closed_port).await.unwrap(), None);

        // Non-TokenTrimmer HTTP server returning 404 or unrelated JSON.
        let mock = MockServer::start_async().await;
        let _m = mock
            .mock_async(|when, then| {
                when.method(GET).path("/__tt/status");
                then.status(200)
                    .header("content-type", "application/json")
                    .body(r#"{"hello":"not-tokentrimmer"}"#);
            })
            .await;
        assert_eq!(fetch_status("127.0.0.1", mock.port()).await.unwrap(), None);
    }

    #[tokio::test]
    async fn fetch_status_round_trips_live_proxy_router_and_formats_output() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(SessionLog::new(dir.path()).unwrap());
        log.append(&LogLine {
            timestamp: "2026-12-19T00:00:00Z".into(),
            mode: "bypass",
            route: "POST /v1/messages",
            model: Some("claude-sonnet-4-6"),
            input_tokens: Some(10_000),
            output_tokens: Some(200),
            cost_usd: Some(0.42),
            preview_cost_usd: None,
            cache_layer: None,
            suggested_route: None,
            suggested_savings_usd: None,
            realized_savings_usd: None,
            request_delta_estimate: RequestDeltaEstimate::Unmeasured,
            trace_id: None,
            provider_cache_read_tokens: Some(9_100),
            provider_cache_write_tokens: Some(900),
            provider_cache_status: Some("hit-and-write"),
            provider_cache_saved_usd: Some(0.18),
            cache_write_surcharge_usd: None,
            cache_miss_cause: None,
            first_divergent_section: None,
            canonicalized_tools: None,
            budget_rejected: None,
        })
        .unwrap();

        let cfg = Config::build(
            0,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Mode::Bypass,
            None,
            true,
            true,
            Some(dir.path().to_path_buf()),
        )
        .with_session_budget_usd(Some(5.0));

        let state = AppState {
            config: Arc::new(cfg),
            http: reqwest::Client::new(),
            log,
            prefix_tracker: Arc::new(Mutex::new(PrefixTracker::new())),
        };
        let app = build_router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let snap = fetch_status("127.0.0.1", port)
            .await
            .unwrap()
            .expect("live proxy status must decode");
        assert!(snap.running);
        assert_eq!(snap.requests, 1);
        assert_eq!(
            format_status_output(Some(&snap), StatusFormat::Statusline).unwrap(),
            "tt $0.42/$5.00 (8%) · cache 91% (+$0.18)"
        );

        let json_out = format_status_output(Some(&snap), StatusFormat::Json).unwrap();
        let parsed: ProxyStatusSnapshot = serde_json::from_str(&json_out).unwrap();
        assert_eq!(parsed, snap);

        handle.abort();
    }
}
