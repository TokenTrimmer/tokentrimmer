//! `tt doctor` — self-diagnosis. Runs the probes a support ticket would, and
//! prints the exact fix per failure:
//!   1. base-URL reachability — DNS/parse + `GET /health` (liveness).
//!   2. live-key validity — authenticated `GET /v1/capabilities`.
//!   3. gateway-vs-CLI version — the `/health` `version` + `git_sha` vs this CLI.
//!   4. MCP config health — whether installed clients (Claude Code, Cursor,
//!      Claude Desktop, Codex CLI, VS Code, Windsurf) register `tokentrimmer`.
//!   5. local `tt proxy` env sanity — whether `ANTHROPIC_BASE_URL` /
//!      `OPENAI_BASE_URL` / `GOOGLE_GEMINI_BASE_URL` point at a local proxy
//!      and whether that port responds.
//!   6. `tt-inspect` availability on `PATH`.
//!   7. today's local `tt proxy` session prompt-cache health — surfaces
//!      cache-thrashing warnings from `~/.tokentrimmer/sessions/YYYY-MM-DD.jsonl`.
//!
//! Non-zero exit if any required check fails, so it drops into CI / a "is my
//! setup right?" flow. Every §1.2-class failure (DNS NXDOMAIN, wrong base URL,
//! dead key, stale CLI vs gateway) becomes a self-diagnosis instead of a ticket.
//!
//! All network is best-effort + short-timeout: doctor is a *diagnostic*, never
//! a blocker. Unconfigured (no key) → the key-validity check is skipped with a
//! clear "run `tt login`" hint, not a failure.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use chrono::{NaiveDate, Utc};
use serde::Deserialize;

use crate::mcp_install::{config_path_for, is_tokentrimmer_configured, McpClient};
use crate::proxy::session::{
    classify_provider_cache_status, normalize_provider_cache_status, ProxyStatusSnapshot,
};
use crate::proxy::status as proxy_status;
use crate::ui;
use crate::{capabilities, context};

const HEALTH_TIMEOUT: Duration = Duration::from_secs(8);
const LOCAL_PROXY_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// Per-file byte ceiling when scanning today's local `tt proxy` JSONL session
/// log so unexpectedly huge logs never stall `tt doctor` or bloat memory.
pub const MAX_SESSION_LOG_BYTES: u64 = 10 * 1024 * 1024;

const TT_INSPECT_INSTALL_HINT: &str = "cargo install --locked tt-inspect-cli";

/// The entry point for `tt doctor`.
///
/// # Errors
/// Returns an error (→ non-zero exit) when any check fails; the final message
/// summarizes the count. A missing key is reported but not a failure (the
/// authenticated round-trip is simply skipped with a hint).
pub async fn run() -> anyhow::Result<()> {
    let mut failures = 0usize;

    // Resolve the base URL the same way every other command does (flag > env >
    // file > built-in default) so doctor reports what `tt chat` would hit.
    let ctx = context::ResolvedContext::load(None, None);
    let (base, base_source) = match ctx.as_ref() {
        Ok(c) => (c.base_url.clone(), c.base_source),
        Err(_) => {
            // No stored config at all → fall back to the default.
            (
                context::DEFAULT_BASE_URL.to_string(),
                context::BaseSource::Default,
            )
        }
    };

    ui::heading("TokenTrimmer doctor");
    println!(
        "  {} {} (source: {})",
        ui::muted().apply_to("base:  "),
        base,
        base_source
    );

    // ── 1. base-URL parse + DNS ─────────────────────────────────────────────
    let health_url = format!("{}/health", base.trim_end_matches('/'));
    let dns_ok = match reqwest::Url::parse(&health_url) {
        Ok(u) => {
            let host = u.host_str().unwrap_or("(no host)");
            match resolve_host(host) {
                Ok(ips) => {
                    if ips.is_empty() {
                        ui::error(&format!("DNS: {host} does not resolve (NXDOMAIN)"));
                        ui::note(
                            "  fix: the base URL's hostname has no DNS A/AAAA record. Point it at",
                        );
                        ui::note("       a live gateway, or `tt login --base-url <live-url>`.");
                        false
                    } else {
                        ui::ok(&format!("DNS: {host} → {}", ips.join(", ")));
                        true
                    }
                }
                Err(e) => {
                    ui::error(&format!("DNS: could not resolve {host}: {e}"));
                    false
                }
            }
        }
        Err(e) => {
            ui::error(&format!("base URL unparseable: {e}"));
            ui::note("  fix: `tt login --base-url https://<host>` with a valid https URL.");
            false
        }
    };
    if !dns_ok {
        failures += 1;
    }

    // ── 2 + 3. GET /health (liveness + gateway version) ────────────────────
    if dns_ok {
        match probe_health(&health_url).await {
            Ok((status, version, git_sha)) => {
                ui::ok(&format!(
                    "gateway: /health → {status} (version {version}, sha {git_sha})"
                ));
                let cli_ver = env!("CARGO_PKG_VERSION");
                if version != cli_ver {
                    ui::note(&format!(
                        "  note: CLI v{cli_ver} vs gateway v{version} — a mismatch is usually fine"
                    ));
                }
            }
            Err(e) => {
                ui::error(&format!("gateway: /health unreachable: {e}"));
                ui::note("  fix: is the gateway running + reachable at the base URL? If the host");
                ui::note(
                    "       resolves but /health 404s, you may be pointing at a non-gateway host.",
                );
                failures += 1;
            }
        }
    }

    // ── 4. live-key validity (one authenticated round-trip) ────────────────
    match ctx.as_ref().ok().and_then(|c| c.api_key.as_ref()) {
        Some(k) if k.expose().starts_with("tt_test_") => {
            ui::note(
                "key:     sandbox token format accepted locally; tt_test_* tokens have no \
                 server-side identity to verify",
            );
        }
        Some(k) => match capabilities::fetch_capabilities(&base, k.expose()).await {
            Ok(_) => {
                ui::ok("key:     GET /v1/capabilities → authenticated OK");
            }
            Err(e) => {
                ui::error(&format!(
                    "key:     GET /v1/capabilities verification failed: {e}"
                ));
                ui::note(
                    "  fix: confirm the gateway supports /v1/capabilities; otherwise re-issue",
                );
                ui::note("       the key and run `tt login --token <new-key>`.");
                failures += 1;
            }
        },
        None => {
            ui::note("key:     none configured (run `tt login` to add one — skipped)");
        }
    }

    // ── 5. MCP config health (Claude, Cursor, Codex, VS Code, Windsurf) ────
    check_mcp_config();

    // ── 6. Local `tt proxy` environment sanity check ───────────────────────
    check_proxy_env().await;

    // ── 7. `tt-inspect` availability on PATH ───────────────────────────────
    check_tt_inspect();

    // ── 8. Today's local `tt proxy` session prompt-cache health ────────────
    check_today_session_cache_health();

    // ── 9. Repo `.tokentrimmer/{inspect,budgets}.toml` config check ────────
    failures += check_repo_inspect_config();

    println!();
    if failures == 0 {
        ui::success("All checks passed.");
        Ok(())
    } else {
        ui::error(&format!(
            "{failures} check(s) failed — see the fix hints above."
        ));
        anyhow::bail!("doctor found {failures} problem(s)")
    }
}

/// Resolve a host to its IPv4/AAAA records (best-effort; uses the std resolver
/// via `to_socket_addrs`).
fn resolve_host(host: &str) -> anyhow::Result<Vec<String>> {
    // to_socket_addrs needs a host:port; use a dummy port (we only want IPs).
    let addrs = (host, 443u16)
        .to_socket_addrs()
        .context("DNS lookup failed")?;
    Ok(addrs.map(|a| a.ip().to_string()).collect())
}

#[derive(Deserialize)]
struct HealthBody {
    status: String,
    version: String,
    git_sha: String,
}

async fn probe_health(url: &str) -> anyhow::Result<(String, String, String)> {
    let body: HealthBody = reqwest::Client::builder()
        .timeout(HEALTH_TIMEOUT)
        .build()
        .context("build HTTP client")?
        .get(url)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?
        .json()
        .await
        .context("decode /health JSON")?;
    Ok((body.status, body.version, body.git_sha))
}

// ── 5. Extended MCP client detection ────────────────────────────────────────

/// Configuration status of one MCP client detected by `tt doctor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpClientStatus {
    /// Config file exists and registers `tokentrimmer`.
    Configured,
    /// Config file exists, but `tokentrimmer` is absent (or file is unparseable).
    MissingServer,
    /// Config file does not exist at the resolved path.
    FileNotFound,
}

/// Result of inspecting one MCP client's config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpClientReport {
    pub client: McpClient,
    pub path: PathBuf,
    pub status: McpClientStatus,
}

/// Pure/offline helper: inspect all supported MCP clients (Claude Code,
/// Cursor, Claude Desktop, Codex CLI, VS Code, Windsurf) under `home` / `cwd`.
#[must_use]
pub fn inspect_mcp_clients(
    os: &str,
    home: Option<&Path>,
    appdata: Option<&Path>,
    cwd: &Path,
) -> Vec<McpClientReport> {
    const CLIENTS: &[McpClient] = &[
        McpClient::ClaudeCode,
        McpClient::Cursor,
        McpClient::ClaudeDesktop,
        McpClient::Codex,
        McpClient::VsCode,
        McpClient::Windsurf,
    ];

    let mut reports = Vec::with_capacity(CLIENTS.len());
    for &client in CLIENTS {
        let resolved = match client {
            McpClient::VsCode => Some(cwd.join(".vscode").join("mcp.json")),
            _ => home.and_then(|h| config_path_for(client, os, h, appdata)),
        };
        let Some(path) = resolved else {
            continue;
        };
        let status = if path.exists() {
            match std::fs::read_to_string(&path) {
                Ok(contents) if is_tokentrimmer_configured(client, &contents) => {
                    McpClientStatus::Configured
                }
                _ => McpClientStatus::MissingServer,
            }
        } else {
            McpClientStatus::FileNotFound
        };
        reports.push(McpClientReport {
            client,
            path,
            status,
        });
    }
    reports
}

/// Check whether any installed MCP client config points at TokenTrimmer
/// (best-effort; not a failure if none installed).
fn check_mcp_config() {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(dirs::home_dir);
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let reports = inspect_mcp_clients(
        std::env::consts::OS,
        home.as_deref(),
        appdata.as_deref(),
        &cwd,
    );
    if reports.is_empty() {
        ui::note("mcp:     no MCP client config path resolvable (HOME unset?) — skipped");
        return;
    }
    for r in reports {
        match r.status {
            McpClientStatus::Configured => ui::ok(&format!(
                "mcp:     {} configured with tokentrimmer ({})",
                r.client.display_name(),
                r.path.display()
            )),
            McpClientStatus::MissingServer => ui::note(&format!(
                "mcp:     {} config found at {} but tokentrimmer server missing — run `tt mcp install --client {}`",
                r.client.display_name(),
                r.path.display(),
                r.client.cli_slug()
            )),
            McpClientStatus::FileNotFound => ui::note(&format!(
                "mcp:     {} config not found at {} — run `tt mcp install --client {}`",
                r.client.display_name(),
                r.path.display(),
                r.client.cli_slug()
            )),
        }
    }
}

// ── 6. Local `tt proxy` environment sanity check ────────────────────────────

/// A loopback `ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL`, or `GOOGLE_GEMINI_BASE_URL`
/// targeting a local proxy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalProxyTarget {
    pub env_var: &'static str,
    pub url: String,
    pub host: String,
    pub port: u16,
}

/// Reachability assessment for one local proxy env var.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyEnvEntry {
    pub target: LocalProxyTarget,
    pub reachable: bool,
}

/// Parse `raw` as a local loopback HTTP(S) proxy URL (e.g.
/// `http://127.0.0.1:31415` or `http://localhost:31415/v1`). Returns `None`
/// for empty, non-HTTP(S), malformed, or remote (non-loopback) URLs.
#[must_use]
pub fn parse_local_proxy_url(env_var: &'static str, raw: &str) -> Option<LocalProxyTarget> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = reqwest::Url::parse(trimmed).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?;
    let address_literal = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    let is_loopback = host.eq_ignore_ascii_case("localhost")
        || address_literal
            .parse::<IpAddr>()
            .is_ok_and(|addr| addr.is_loopback());
    if !is_loopback {
        return None;
    }
    let port = url.port_or_known_default()?;
    Some(LocalProxyTarget {
        env_var,
        url: trimmed.to_owned(),
        host: address_literal.to_owned(),
        port,
    })
}

/// Pure/mockable proxy environment check: inspects `ANTHROPIC_BASE_URL`,
/// `OPENAI_BASE_URL`, and `GOOGLE_GEMINI_BASE_URL` and evaluates reachability
/// via `probe_reachable(host, port)`.
pub fn inspect_proxy_env<F>(
    anthropic_base_url: Option<&str>,
    openai_base_url: Option<&str>,
    gemini_base_url: Option<&str>,
    mut probe_reachable: F,
) -> Vec<ProxyEnvEntry>
where
    F: FnMut(&str, u16) -> bool,
{
    let mut entries = Vec::new();
    for (env_var, raw) in [
        ("ANTHROPIC_BASE_URL", anthropic_base_url),
        ("OPENAI_BASE_URL", openai_base_url),
        ("GOOGLE_GEMINI_BASE_URL", gemini_base_url),
    ] {
        if let Some(target) = raw.and_then(|v| parse_local_proxy_url(env_var, v)) {
            let reachable = probe_reachable(&target.host, target.port);
            entries.push(ProxyEnvEntry { target, reachable });
        }
    }
    entries
}

/// Format the human-facing diagnostic message for one local proxy env entry.
#[must_use]
pub fn format_proxy_env_entry(entry: &ProxyEnvEntry) -> String {
    let env_var = entry.target.env_var;
    let url = &entry.target.url;
    let port = entry.target.port;
    if entry.reachable {
        format!("proxy:   {env_var}={url} → local tt proxy routing active (port {port} reachable)")
    } else {
        format!(
            "proxy:   {env_var}={url} points at local tt proxy, but port {port} is unreachable — start `tt proxy --port {port}`"
        )
    }
}

/// Format the human-facing diagnostic message for one local proxy env entry,
/// appending a concise `live: ...` summary when a reachable loopback listener
/// responded to `GET /__tt/status` with a valid [`ProxyStatusSnapshot`].
#[must_use]
pub fn format_proxy_env_entry_with_status(
    entry: &ProxyEnvEntry,
    live_status: Option<&ProxyStatusSnapshot>,
) -> String {
    let base = format_proxy_env_entry(entry);
    if entry.reachable {
        if let Some(snapshot) = live_status {
            let summary = proxy_status::format_statusline(snapshot);
            return format!("{base} — live: {summary}");
        }
    }
    base
}

fn probe_loopback_port(host: &str, port: u16) -> bool {
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    for addr in addrs {
        if TcpStream::connect_timeout(&addr, LOCAL_PROXY_PROBE_TIMEOUT).is_ok() {
            return true;
        }
    }
    false
}

const PROXY_ENV_UNSET_HINT: &str =
    "proxy:   ANTHROPIC_BASE_URL / OPENAI_BASE_URL / GOOGLE_GEMINI_BASE_URL not pointed at local tt proxy \
     (run `eval \"$(tt proxy env)\"` to export all 3 provider base URLs, or set ANTHROPIC_BASE_URL=http://127.0.0.1:31415, OPENAI_BASE_URL=http://127.0.0.1:31415/v1, GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:31415)";

/// Return the remediation hint printed by `tt doctor` when no local proxy env
/// variables are currently exported.
#[must_use]
pub fn format_proxy_env_unset_hint() -> &'static str {
    PROXY_ENV_UNSET_HINT
}

async fn check_proxy_env() {
    let anthropic = std::env::var("ANTHROPIC_BASE_URL").ok();
    let openai = std::env::var("OPENAI_BASE_URL").ok();
    let gemini = std::env::var("GOOGLE_GEMINI_BASE_URL").ok();
    let entries = inspect_proxy_env(
        anthropic.as_deref(),
        openai.as_deref(),
        gemini.as_deref(),
        probe_loopback_port,
    );
    if entries.is_empty() {
        ui::note(format_proxy_env_unset_hint());
        return;
    }
    let mut probed_status: HashMap<(String, u16), Option<ProxyStatusSnapshot>> = HashMap::new();
    for entry in entries {
        let live_status = if entry.reachable {
            let key = (entry.target.host.clone(), entry.target.port);
            if let Some(cached) = probed_status.get(&key) {
                cached.clone()
            } else {
                let fetched = proxy_status::fetch_status(&entry.target.host, entry.target.port)
                    .await
                    .ok()
                    .flatten();
                probed_status.insert(key, fetched.clone());
                fetched
            }
        } else {
            None
        };
        let msg = format_proxy_env_entry_with_status(&entry, live_status.as_ref());
        if entry.reachable {
            ui::ok(&msg);
        } else {
            ui::warn(&msg);
        }
    }
}

// ── 7. `tt-inspect` availability on PATH ────────────────────────────────────

/// Locate an executable named `binary` in the given `PATH` value (pure/offline).
#[must_use]
pub fn find_binary_in_path(binary: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{binary}.exe"));
            if is_executable_file(&exe) {
                return Some(exe);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn check_tt_inspect() {
    match find_binary_in_path("tt-inspect", std::env::var_os("PATH").as_deref()) {
        Some(path) => {
            ui::ok(&format!(
                "inspect: tt-inspect available ({})",
                path.display()
            ));
        }
        None => {
            ui::note(&format!(
                "inspect: tt-inspect not found on PATH — install via `{TT_INSPECT_INSTALL_HINT}`"
            ));
        }
    }
}

// ── 8. Today's local `tt proxy` session prompt-cache health ─────────────────

#[derive(Debug, Default, Deserialize)]
struct SessionLogRecord {
    #[serde(default)]
    cost_usd: Option<f64>,
    #[serde(default)]
    provider_cache_read_tokens: Option<u64>,
    #[serde(default)]
    provider_cache_write_tokens: Option<u64>,
    #[serde(default)]
    provider_cache_status: Option<String>,
    #[serde(default)]
    provider_cache_saved_usd: Option<f64>,
}

/// Bounded summary of today's local `tt proxy` JSONL session log.
#[derive(Debug, Clone, PartialEq)]
pub struct TodaySessionCacheHealth {
    pub path: PathBuf,
    pub log_found: bool,
    pub requests: u64,
    pub spend_usd: f64,
    pub provider_cache_read_tokens: u64,
    pub provider_cache_write_tokens: u64,
    pub provider_cache_saved_usd: f64,
    pub provider_cache_hit_events: u64,
    pub provider_cache_write_events: u64,
    pub provider_cache_thrash_events: u64,
    pub malformed_lines_skipped: u64,
    pub truncated: bool,
}

impl TodaySessionCacheHealth {
    /// Ratio of provider prompt-cache read tokens to total prompt-cache tokens
    /// (`read / (read + write)`), or `None` when no cache activity was logged.
    #[must_use]
    pub fn hit_ratio(&self) -> Option<f64> {
        let total = self
            .provider_cache_read_tokens
            .saturating_add(self.provider_cache_write_tokens);
        if total == 0 {
            None
        } else {
            Some(self.provider_cache_read_tokens as f64 / total as f64)
        }
    }
}

/// Synthesized local session prompt-cache diagnosis for `tt doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCacheDiagnosis {
    NoLog(String),
    Healthy(String),
    Thrashing(String),
}

fn finite_nonneg(v: f64) -> Option<f64> {
    (v.is_finite() && v >= 0.0).then_some(if v == 0.0 { 0.0 } else { v })
}

/// Pure/offline bounded parser for `{sessions_dir}/{YYYY-MM-DD}.jsonl`.
#[must_use]
pub fn read_session_cache_health(
    sessions_dir: &Path,
    today_utc: NaiveDate,
    max_file_bytes: u64,
) -> TodaySessionCacheHealth {
    let date_str = today_utc.format("%Y-%m-%d").to_string();
    let path = sessions_dir.join(format!("{date_str}.jsonl"));

    let mut health = TodaySessionCacheHealth {
        path: path.clone(),
        log_found: false,
        requests: 0,
        spend_usd: 0.0,
        provider_cache_read_tokens: 0,
        provider_cache_write_tokens: 0,
        provider_cache_saved_usd: 0.0,
        provider_cache_hit_events: 0,
        provider_cache_write_events: 0,
        provider_cache_thrash_events: 0,
        malformed_lines_skipped: 0,
        truncated: false,
    };

    let file = match File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return health,
        Err(_) => return health,
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return health;
    }
    health.log_found = true;

    let mut reader = BufReader::new(file.take(max_file_bytes.saturating_add(1)));
    let mut bytes_read: u64 = 0;
    let mut raw_line: Vec<u8> = Vec::new();
    loop {
        raw_line.clear();
        let n = match reader.read_until(b'\n', &mut raw_line) {
            Ok(0) => break,
            Ok(n) => n as u64,
            Err(_) => {
                health.malformed_lines_skipped += 1;
                break;
            }
        };
        if bytes_read.saturating_add(n) > max_file_bytes {
            health.truncated = true;
            break;
        }
        bytes_read += n;

        let Ok(line) = std::str::from_utf8(&raw_line) else {
            health.malformed_lines_skipped += 1;
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<SessionLogRecord>(trimmed) else {
            health.malformed_lines_skipped += 1;
            continue;
        };

        health.requests += 1;
        if let Some(cost) = rec.cost_usd.and_then(finite_nonneg) {
            health.spend_usd += cost;
        }

        let read_tokens = rec.provider_cache_read_tokens.unwrap_or(0);
        let write_tokens = rec.provider_cache_write_tokens.unwrap_or(0);
        health.provider_cache_read_tokens = health
            .provider_cache_read_tokens
            .saturating_add(read_tokens);
        health.provider_cache_write_tokens = health
            .provider_cache_write_tokens
            .saturating_add(write_tokens);

        if let Some(saved) = rec.provider_cache_saved_usd.and_then(finite_nonneg) {
            health.provider_cache_saved_usd += saved;
        }

        if let Some(status) = rec
            .provider_cache_status
            .as_deref()
            .and_then(normalize_provider_cache_status)
            .or_else(|| classify_provider_cache_status(read_tokens, write_tokens))
        {
            match status {
                "hit" | "hit-and-write" => health.provider_cache_hit_events += 1,
                "write" => health.provider_cache_write_events += 1,
                "thrash" => health.provider_cache_thrash_events += 1,
                _ => {}
            }
        }
    }

    health
}

/// Produce the user-facing diagnosis line for today's local `tt proxy` log.
#[must_use]
pub fn diagnose_session_cache_health(health: &TodaySessionCacheHealth) -> SessionCacheDiagnosis {
    if !health.log_found || health.requests == 0 {
        return SessionCacheDiagnosis::NoLog(format!(
            "session: no local `tt proxy` activity logged today ({})",
            health.path.display()
        ));
    }

    if health.provider_cache_thrash_events > 0 {
        let ratio_str = health
            .hit_ratio()
            .map(|r| format!("{:.0}%", r * 100.0))
            .unwrap_or_else(|| "n/a".to_string());
        return SessionCacheDiagnosis::Thrashing(format!(
            "session: {} prompt-cache thrash event(s) today (hit ratio {ratio_str}, {} req, ${:.4} spend) — run `tt-inspect . --fix-dry-run` or `tt mcp` `inspect_prompt_cache`",
            health.provider_cache_thrash_events, health.requests, health.spend_usd
        ));
    }

    if let Some(ratio) = health.hit_ratio() {
        SessionCacheDiagnosis::Healthy(format!(
            "session: {} req today (${:.4} spend, prompt-cache hit ratio {:.0}%, saved ${:.4})",
            health.requests,
            health.spend_usd,
            ratio * 100.0,
            health.provider_cache_saved_usd
        ))
    } else {
        SessionCacheDiagnosis::Healthy(format!(
            "session: {} req today (${:.4} spend, no provider cache activity yet)",
            health.requests, health.spend_usd
        ))
    }
}

fn check_today_session_cache_health() {
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
    else {
        return;
    };
    let sessions_dir = home.join(".tokentrimmer").join("sessions");
    let health = read_session_cache_health(
        &sessions_dir,
        Utc::now().date_naive(),
        MAX_SESSION_LOG_BYTES,
    );
    match diagnose_session_cache_health(&health) {
        SessionCacheDiagnosis::NoLog(msg) => ui::note(&msg),
        SessionCacheDiagnosis::Healthy(msg) => ui::ok(&msg),
        SessionCacheDiagnosis::Thrashing(msg) => ui::warn(&msg),
    }
}

// ── 9. Repo `.tokentrimmer/{inspect,budgets}.toml` validation ───────────────

const DEFAULT_BUDGETS_REL_PATH: &str = ".tokentrimmer/budgets.toml";

/// Validation state of a single repository config file discovered by `tt doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoConfigState {
    Absent,
    Valid {
        path: PathBuf,
        detail: String,
    },
    Invalid {
        path: Option<PathBuf>,
        error: String,
    },
}

/// Combined validation report for `.tokentrimmer/inspect.toml` and
/// `.tokentrimmer/budgets.toml` in the current repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInspectConfigReport {
    pub inspect_toml: RepoConfigState,
    pub budgets_toml: RepoConfigState,
}

impl RepoInspectConfigReport {
    #[must_use]
    pub fn has_errors(&self) -> bool {
        matches!(self.inspect_toml, RepoConfigState::Invalid { .. })
            || matches!(self.budgets_toml, RepoConfigState::Invalid { .. })
    }

    #[must_use]
    pub fn error_count(&self) -> usize {
        usize::from(matches!(self.inspect_toml, RepoConfigState::Invalid { .. }))
            + usize::from(matches!(self.budgets_toml, RepoConfigState::Invalid { .. }))
    }
}

/// Walk up from `start` looking for `.tokentrimmer/budgets.toml`, stopping at
/// the repository `.git` boundary (matching `tt_inspect_cli::config::discover_config_path`).
#[must_use]
pub fn discover_budgets_path(start: &Path) -> Option<PathBuf> {
    let abs = if start.is_absolute() {
        start.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(start)
    } else {
        start.to_path_buf()
    };
    let start_dir = if abs.is_dir() {
        abs
    } else {
        abs.parent().unwrap_or(&abs).to_path_buf()
    };
    let canonical_start = std::fs::canonicalize(&start_dir).unwrap_or(start_dir);
    for dir in canonical_start.ancestors() {
        let candidate = dir.join(DEFAULT_BUDGETS_REL_PATH);
        if candidate.exists() || candidate.symlink_metadata().is_ok() {
            return Some(candidate);
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    None
}

/// Pure/offline check validating discovered `.tokentrimmer/inspect.toml` (via
/// `tt_inspect_cli::config::load_for_paths`) and `.tokentrimmer/budgets.toml`
/// (via `tt_inspect_cli::budgets::BudgetFile`).
#[must_use]
pub fn inspect_repo_config(start_dir: &Path) -> RepoInspectConfigReport {
    let scan_paths = vec![start_dir.to_path_buf()];
    let inspect_toml = match tt_inspect_cli::config::load_for_paths(&scan_paths, None, false) {
        Ok(Some(loaded)) => {
            let mut parts = Vec::new();
            if let Some(fail_on) = loaded.config.fail_on.as_deref() {
                parts.push(format!("fail_on={fail_on}"));
            }
            if let Some(only) = loaded.config.only.as_ref() {
                parts.push(format!("only={}", only.len()));
            }
            if let Some(exclude) = loaded.config.exclude.as_ref() {
                parts.push(format!("exclude={}", exclude.len()));
            }
            if let Some(ignore) = loaded.config.ignore_paths.as_ref() {
                parts.push(format!("ignore_paths={}", ignore.len()));
            }
            let detail = if parts.is_empty() {
                "valid".to_string()
            } else {
                parts.join(", ")
            };
            RepoConfigState::Valid {
                path: loaded.path,
                detail,
            }
        }
        Ok(None) => RepoConfigState::Absent,
        Err(err) => RepoConfigState::Invalid {
            path: tt_inspect_cli::config::discover_config_path(start_dir),
            error: err.to_string(),
        },
    };

    let budgets_toml = match discover_budgets_path(start_dir) {
        None => RepoConfigState::Absent,
        Some(path) => match tt_inspect_cli::budgets::BudgetFile::load(&path) {
            Ok(budgets) => {
                let mut invalid_msg: Option<String> = None;
                if let Some(ref g) = budgets.global {
                    if !g.max_pr_delta_usd.is_finite() || g.max_pr_delta_usd < 0.0 {
                        invalid_msg = Some(format!(
                            "invalid [global].max_pr_delta_usd={} (must be finite and >= 0.0)",
                            g.max_pr_delta_usd
                        ));
                    }
                }
                if invalid_msg.is_none() {
                    for (glob, gb) in &budgets.globs {
                        if !gb.max_call_usd.is_finite() || gb.max_call_usd < 0.0 {
                            invalid_msg = Some(format!(
                                "invalid [globs.\"{glob}\"].max_call_usd={} (must be finite and >= 0.0)",
                                gb.max_call_usd
                            ));
                            break;
                        }
                    }
                }
                if let Some(error) = invalid_msg {
                    RepoConfigState::Invalid {
                        path: Some(path),
                        error,
                    }
                } else {
                    let mut parts = Vec::new();
                    if let Some(ref g) = budgets.global {
                        let mode = if g.warn_only { "warn_only" } else { "enforced" };
                        parts.push(format!("max_pr_delta=${:.2} ({mode})", g.max_pr_delta_usd));
                    }
                    if !budgets.globs.is_empty() {
                        parts.push(format!("{} glob cap(s)", budgets.globs.len()));
                    }
                    let detail = if parts.is_empty() {
                        "valid (empty)".to_string()
                    } else {
                        parts.join(", ")
                    };
                    RepoConfigState::Valid { path, detail }
                }
            }
            Err(err) => RepoConfigState::Invalid {
                path: Some(path),
                error: err.to_string(),
            },
        },
    };

    RepoInspectConfigReport {
        inspect_toml,
        budgets_toml,
    }
}

fn check_repo_inspect_config() -> usize {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let report = inspect_repo_config(&cwd);

    if matches!(report.inspect_toml, RepoConfigState::Absent)
        && matches!(report.budgets_toml, RepoConfigState::Absent)
    {
        ui::note(
            "config:  no .tokentrimmer/inspect.toml or .tokentrimmer/budgets.toml found in this repo (run `tt inspect init` to scaffold)",
        );
        return 0;
    }

    match &report.inspect_toml {
        RepoConfigState::Valid { path, detail } => {
            ui::ok(&format!("config:  {} valid ({detail})", path.display()))
        }
        RepoConfigState::Invalid { path, error } => {
            let label = path
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| ".tokentrimmer/inspect.toml".to_string());
            ui::error(&format!("config:  {label} is invalid: {error}"));
            ui::note(
                "  fix: repair TOML syntax/fields or unknown rule IDs (run `tt inspect --list-rules` or regenerate with `tt inspect init --force`).",
            );
        }
        RepoConfigState::Absent => ui::note(
            "config:  .tokentrimmer/inspect.toml not found (run `tt inspect init` to scaffold)",
        ),
    }

    match &report.budgets_toml {
        RepoConfigState::Valid { path, detail } => {
            ui::ok(&format!("config:  {} valid ({detail})", path.display()))
        }
        RepoConfigState::Invalid { path, error } => {
            let label = path
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| ".tokentrimmer/budgets.toml".to_string());
            ui::error(&format!("config:  {label} is invalid: {error}"));
            ui::note(
                "  fix: repair `.tokentrimmer/budgets.toml` strict schema keys (`[global].max_pr_delta_usd`, `[globs.\"<pattern>\"].max_call_usd`) or regenerate with `tt inspect init --force`.",
            );
        }
        RepoConfigState::Absent => ui::note(
            "config:  .tokentrimmer/budgets.toml not found (run `tt inspect init` to scaffold)",
        ),
    }

    report.error_count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_mcp_detection_recognizes_codex_vscode_and_windsurf() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();

        // Codex CLI (~/.codex/config.toml) configured with [mcp_servers.tokentrimmer].
        let codex_path = home.path().join(".codex").join("config.toml");
        std::fs::create_dir_all(codex_path.parent().unwrap()).unwrap();
        std::fs::write(
            &codex_path,
            "[mcp_servers.tokentrimmer]\ncommand = \"tt\"\nargs = [\"mcp\"]\n",
        )
        .unwrap();

        // VS Code (.vscode/mcp.json) configured with servers.tokentrimmer.
        let vscode_path = workspace.path().join(".vscode").join("mcp.json");
        std::fs::create_dir_all(vscode_path.parent().unwrap()).unwrap();
        std::fs::write(
            &vscode_path,
            r#"{"servers":{"tokentrimmer":{"type":"stdio","command":"tt","args":["mcp"]}}}"#,
        )
        .unwrap();

        // Windsurf (~/.codeium/windsurf/mcp_config.json) present, but missing tokentrimmer.
        let windsurf_path = home
            .path()
            .join(".codeium")
            .join("windsurf")
            .join("mcp_config.json");
        std::fs::create_dir_all(windsurf_path.parent().unwrap()).unwrap();
        std::fs::write(
            &windsurf_path,
            r#"{"mcpServers":{"other":{"command":"other"}}}"#,
        )
        .unwrap();

        let reports = inspect_mcp_clients("macos", Some(home.path()), None, workspace.path());
        let status_for = |client: McpClient| {
            reports
                .iter()
                .find(|r| r.client == client)
                .unwrap_or_else(|| panic!("missing report for {client:?}"))
                .status
        };

        assert_eq!(status_for(McpClient::Codex), McpClientStatus::Configured);
        assert_eq!(status_for(McpClient::VsCode), McpClientStatus::Configured);
        assert_eq!(
            status_for(McpClient::Windsurf),
            McpClientStatus::MissingServer
        );
        assert_eq!(
            status_for(McpClient::ClaudeCode),
            McpClientStatus::FileNotFound
        );

        // Now add tokentrimmer to Windsurf and verify detection flips to Configured.
        std::fs::write(
            &windsurf_path,
            r#"{"mcpServers":{"tokentrimmer":{"command":"tt","args":["mcp"]}}}"#,
        )
        .unwrap();
        let reports2 = inspect_mcp_clients("macos", Some(home.path()), None, workspace.path());
        assert_eq!(
            reports2
                .iter()
                .find(|r| r.client == McpClient::Windsurf)
                .unwrap()
                .status,
            McpClientStatus::Configured
        );
    }

    #[test]
    fn proxy_env_check_detects_loopback_urls_and_reports_reachability() {
        // Remote or unset env vars are ignored.
        assert!(inspect_proxy_env(
            Some("https://api.anthropic.com"),
            Some("https://api.openai.com/v1"),
            Some("https://generativelanguage.googleapis.com"),
            |_, _| panic!("remote URLs must not be probed"),
        )
        .is_empty());
        assert!(inspect_proxy_env(None, Some("not-a-url"), None, |_, _| false).is_empty());

        // Loopback URLs trigger pure, mockable reachability evaluation.
        let mut probed = Vec::new();
        let entries = inspect_proxy_env(
            Some("http://127.0.0.1:31415"),
            Some("http://localhost:31415/v1"),
            Some("http://127.0.0.1:31415"),
            |host, port| {
                probed.push((host.to_string(), port));
                host == "127.0.0.1"
            },
        );
        assert_eq!(entries.len(), 3);
        assert_eq!(
            probed,
            vec![
                ("127.0.0.1".to_string(), 31415),
                ("localhost".to_string(), 31415),
                ("127.0.0.1".to_string(), 31415),
            ]
        );
        assert_eq!(entries[0].target.env_var, "ANTHROPIC_BASE_URL");
        assert!(entries[0].reachable);
        let ok_msg = format_proxy_env_entry(&entries[0]);
        assert!(
            ok_msg.contains("local tt proxy routing active"),
            "msg = {ok_msg}"
        );
        assert!(ok_msg.contains("port 31415 reachable"), "msg = {ok_msg}");

        assert_eq!(entries[1].target.env_var, "OPENAI_BASE_URL");
        assert!(!entries[1].reachable);
        let warn_msg = format_proxy_env_entry(&entries[1]);
        assert!(warn_msg.contains("unreachable"), "msg = {warn_msg}");
        assert!(
            warn_msg.contains("tt proxy --port 31415"),
            "msg = {warn_msg}"
        );

        assert_eq!(entries[2].target.env_var, "GOOGLE_GEMINI_BASE_URL");
        assert!(entries[2].reachable);
        let gem_msg = format_proxy_env_entry(&entries[2]);
        assert!(
            gem_msg.contains("GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:31415"),
            "msg = {gem_msg}"
        );

        // IPv6 loopback is also recognized.
        let v6 = parse_local_proxy_url("OPENAI_BASE_URL", "http://[::1]:31415/v1")
            .expect("IPv6 loopback must parse");
        assert_eq!(v6.host, "::1");
        assert_eq!(v6.port, 31415);

        // Unset remediation hint recommends `eval "$(tt proxy env)"`.
        let hint = format_proxy_env_unset_hint();
        assert!(
            hint.contains(r#"eval "$(tt proxy env)""#),
            "unset hint must mention tt proxy env: {hint}"
        );
        assert!(hint.contains("ANTHROPIC_BASE_URL"));
        assert!(hint.contains("OPENAI_BASE_URL"));
        assert!(hint.contains("GOOGLE_GEMINI_BASE_URL"));
    }

    #[test]
    fn tt_inspect_path_lookup_finds_executable_and_handles_missing() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("tt-inspect");
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Non-executable file should not match.
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(
                find_binary_in_path("tt-inspect", Some(dir.path().as_os_str())),
                None
            );
            // Executable bit set → detected.
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        assert_eq!(
            find_binary_in_path("tt-inspect", Some(dir.path().as_os_str())),
            Some(bin)
        );
        assert_eq!(find_binary_in_path("tt-inspect", None), None);
    }

    #[test]
    fn today_session_cache_health_warns_on_thrash_and_reports_healthy_and_missing() {
        let dir = tempfile::tempdir().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();

        // 1. Missing session file → NoLog.
        let empty = read_session_cache_health(dir.path(), today, MAX_SESSION_LOG_BYTES);
        assert!(!empty.log_found);
        assert!(matches!(
            diagnose_session_cache_health(&empty),
            SessionCacheDiagnosis::NoLog(_)
        ));

        // 2. Thrash events in today's JSONL (plus a malformed line skipped safely) → Thrashing warning.
        let log_path = dir.path().join("2026-12-18.jsonl");
        let lines = [
            r#"{"cost_usd":0.05,"provider_cache_read_tokens":2000,"provider_cache_write_tokens":0,"provider_cache_status":"hit","provider_cache_saved_usd":0.0054}"#,
            r#"{"cost_usd":0.12,"provider_cache_read_tokens":500,"provider_cache_write_tokens":4500,"provider_cache_status":"thrash","provider_cache_saved_usd":0.0010}"#,
            r#"{"cost_usd":0.10,"provider_cache_read_tokens":500,"provider_cache_write_tokens":2500}"#, // inferred thrash (read < write)
            "not valid json line",
        ];
        std::fs::write(&log_path, lines.join("\n") + "\n").unwrap();

        let thrash = read_session_cache_health(dir.path(), today, MAX_SESSION_LOG_BYTES);
        assert!(thrash.log_found);
        assert_eq!(thrash.requests, 3);
        assert_eq!(thrash.malformed_lines_skipped, 1);
        assert_eq!(thrash.provider_cache_hit_events, 1);
        assert_eq!(thrash.provider_cache_thrash_events, 2);
        assert_eq!(thrash.provider_cache_read_tokens, 3_000);
        assert_eq!(thrash.provider_cache_write_tokens, 7_000);
        assert!((thrash.hit_ratio().unwrap() - 0.30).abs() < 1e-12);
        assert!(!thrash.truncated);

        match diagnose_session_cache_health(&thrash) {
            SessionCacheDiagnosis::Thrashing(msg) => {
                assert!(
                    msg.contains("2 prompt-cache thrash event(s)"),
                    "msg = {msg}"
                );
                assert!(msg.contains("hit ratio 30%"), "msg = {msg}");
                assert!(msg.contains("tt-inspect . --fix-dry-run"), "msg = {msg}");
                assert!(msg.contains("inspect_prompt_cache"), "msg = {msg}");
            }
            other => panic!("expected Thrashing diagnosis, got {other:?}"),
        }

        // 3. Bounded read truncates cleanly when max_file_bytes is exceeded.
        let cap_after_first_line = (lines[0].len() + 1) as u64;
        let truncated = read_session_cache_health(dir.path(), today, cap_after_first_line);
        assert!(truncated.truncated);
        assert_eq!(truncated.requests, 1);

        // 4. Healthy cache session without thrash → Healthy ok line.
        std::fs::write(
            &log_path,
            "{\"cost_usd\":0.02,\"provider_cache_read_tokens\":9000,\"provider_cache_write_tokens\":1000,\"provider_cache_status\":\"hit-and-write\",\"provider_cache_saved_usd\":0.0243}\n",
        )
        .unwrap();
        let healthy = read_session_cache_health(dir.path(), today, MAX_SESSION_LOG_BYTES);
        assert_eq!(healthy.provider_cache_thrash_events, 0);
        match diagnose_session_cache_health(&healthy) {
            SessionCacheDiagnosis::Healthy(msg) => {
                assert!(msg.contains("1 req today"), "msg = {msg}");
                assert!(msg.contains("hit ratio 90%"), "msg = {msg}");
                assert!(msg.contains("saved $0.0243"), "msg = {msg}");
            }
            other => panic!("expected Healthy diagnosis, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn proxy_env_live_status_enriches_tt_proxy_and_ignores_non_tt_listeners() {
        use crate::proxy::config::{Config, Mode};
        use crate::proxy::listener::build_router;
        use crate::proxy::prefix_diff::PrefixTracker;
        use crate::proxy::routes::anthropic::AppState;
        use crate::proxy::session::{LogLine, RequestDeltaEstimate, SessionLog};
        use httpmock::prelude::*;
        use std::net::{Ipv4Addr, SocketAddr};
        use std::sync::{Arc, Mutex};

        // 1. Live `tt proxy` listener populates `live: tt ...`.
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

        let live_entry = ProxyEnvEntry {
            target: LocalProxyTarget {
                env_var: "ANTHROPIC_BASE_URL",
                url: format!("http://127.0.0.1:{port}"),
                host: "127.0.0.1".into(),
                port,
            },
            reachable: true,
        };
        let fetched = proxy_status::fetch_status(&live_entry.target.host, live_entry.target.port)
            .await
            .ok()
            .flatten();
        let msg = format_proxy_env_entry_with_status(&live_entry, fetched.as_ref());
        assert!(
            msg.contains("live: tt $0.42/$5.00 (8%) · cache 91% (+$0.18)"),
            "msg = {msg}"
        );
        handle.abort();

        // 2. Non-TokenTrimmer loopback listener degrades cleanly without `live:`.
        let other = MockServer::start_async().await;
        let _m = other
            .mock_async(|when, then| {
                when.method(GET).path("/__tt/status");
                then.status(404).body("not found");
            })
            .await;
        let non_tt_entry = ProxyEnvEntry {
            target: LocalProxyTarget {
                env_var: "OPENAI_BASE_URL",
                url: format!("http://127.0.0.1:{}/v1", other.port()),
                host: "127.0.0.1".into(),
                port: other.port(),
            },
            reachable: true,
        };
        let non_tt_status =
            proxy_status::fetch_status(&non_tt_entry.target.host, non_tt_entry.target.port)
                .await
                .ok()
                .flatten();
        assert_eq!(non_tt_status, None);
        let non_tt_msg = format_proxy_env_entry_with_status(&non_tt_entry, non_tt_status.as_ref());
        assert!(!non_tt_msg.contains("live:"), "msg = {non_tt_msg}");
        assert!(non_tt_msg.contains("reachable"), "msg = {non_tt_msg}");
    }

    #[test]
    fn repo_inspect_config_check_handles_absent_valid_and_invalid_configs() {
        // 1. Absent configs inside a git-bounded repo pass cleanly with zero errors.
        let absent_repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(absent_repo.path().join(".git")).unwrap();
        let nested = absent_repo.path().join("src/api");
        std::fs::create_dir_all(&nested).unwrap();

        let absent = inspect_repo_config(&nested);
        assert_eq!(absent.inspect_toml, RepoConfigState::Absent);
        assert_eq!(absent.budgets_toml, RepoConfigState::Absent);
        assert!(!absent.has_errors());
        assert_eq!(absent.error_count(), 0);

        // 2. Valid inspect.toml and budgets.toml discovered from nested dir pass cleanly.
        let valid_repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(valid_repo.path().join(".git")).unwrap();
        std::fs::create_dir_all(valid_repo.path().join(".tokentrimmer")).unwrap();
        let valid_nested = valid_repo.path().join("src/handlers");
        std::fs::create_dir_all(&valid_nested).unwrap();
        std::fs::write(
            valid_repo.path().join(".tokentrimmer/inspect.toml"),
            "fail_on = \"high\"\nexclude = [\"output-no-max-tokens\"]\nignore_paths = [\"tests/**\"]\n",
        )
        .unwrap();
        std::fs::write(
            valid_repo.path().join(".tokentrimmer/budgets.toml"),
            "[global]\nmax_pr_delta_usd = 5.0\n\n[globs.\"src/**\"]\nmax_call_usd = 0.25\n",
        )
        .unwrap();

        let valid = inspect_repo_config(&valid_nested);
        assert!(!valid.has_errors());
        assert_eq!(valid.error_count(), 0);
        match valid.inspect_toml {
            RepoConfigState::Valid { ref detail, .. } => {
                assert!(detail.contains("fail_on=high"), "detail = {detail}");
                assert!(detail.contains("exclude=1"), "detail = {detail}");
            }
            other => panic!("expected Valid inspect.toml, got {other:?}"),
        }
        match valid.budgets_toml {
            RepoConfigState::Valid { ref detail, .. } => {
                assert!(detail.contains("max_pr_delta=$5.00"), "detail = {detail}");
                assert!(detail.contains("1 glob cap(s)"), "detail = {detail}");
            }
            other => panic!("expected Valid budgets.toml, got {other:?}"),
        }

        // 3. Invalid inspect.toml (unknown rule ID) and invalid budgets.toml (unknown key) fail clearly.
        let broken_repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(broken_repo.path().join(".git")).unwrap();
        std::fs::create_dir_all(broken_repo.path().join(".tokentrimmer")).unwrap();
        std::fs::write(
            broken_repo.path().join(".tokentrimmer/inspect.toml"),
            "only = [\"model-deprected\"]\n",
        )
        .unwrap();
        std::fs::write(
            broken_repo.path().join(".tokentrimmer/budgets.toml"),
            "[global]\nunknown_budget_key = 1.0\n",
        )
        .unwrap();

        let broken = inspect_repo_config(broken_repo.path());
        assert!(broken.has_errors());
        assert_eq!(broken.error_count(), 2);
        match broken.inspect_toml {
            RepoConfigState::Invalid { ref error, .. } => {
                assert!(
                    error.contains("did you mean 'model-deprecated'?"),
                    "error = {error}"
                );
            }
            other => panic!("expected Invalid inspect.toml, got {other:?}"),
        }
        match broken.budgets_toml {
            RepoConfigState::Invalid { ref error, .. } => {
                assert!(error.contains("unknown field"), "error = {error}");
            }
            other => panic!("expected Invalid budgets.toml, got {other:?}"),
        }
    }
}
