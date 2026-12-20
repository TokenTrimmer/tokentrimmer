//! `tt proxy run -- <COMMAND> [ARGS...]` — one-shot ephemeral session wrapper.
//!
//! Spawns a local loopback proxy on `127.0.0.1:0` (or an explicit `--port`),
//! runs `<COMMAND> [ARGS...]` with inherited TTY stdio and child-scoped
//! provider base URL environment variables, cleanly shuts down the proxy when
//! the child exits, prints the end-of-session spend + prompt-cache + thrash +
//! stabilized-tools summary strictly to **stderr** (never polluting child
//! stdout), and propagates the child's exact exit code.

use std::io::{IsTerminal, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tokio::process::{Child, Command};

use crate::proxy::config::{Config, CredentialPolicy, Mode};
use crate::proxy::listener::spawn_bound;
use crate::proxy::session::{build_run_summary_json, Rollup, RunSummaryJson};
use crate::proxy::tui::{self, HudConfig};

/// Graceful listener drain timeout once the wrapped child has already exited.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Resolve the effective proxy [`Mode`] for `tt proxy run`.
///
/// - Explicit `--mode` is always honored.
/// - When `--mode` is omitted, defaults to [`Mode::Bypass`] if no TokenTrimmer
///   API key / login token is present (so zero-account local developers can run
///   `tt proxy run -- claude` immediately), or [`Mode::Gateway`] when a key is
///   configured.
#[must_use]
pub fn resolve_run_mode(explicit_mode: Option<Mode>, has_api_key: bool) -> Mode {
    match explicit_mode {
        Some(mode) => mode,
        None if has_api_key => Mode::Gateway,
        None => Mode::Bypass,
    }
}

/// Build the child-scoped proxy environment variables matching `tt proxy env`
/// conventions (`ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL`,
/// `GOOGLE_GEMINI_BASE_URL`, `TT_PROXY_PORT`, `TT_PROXY_STATUS_URL`).
#[must_use]
pub fn child_env_vars(addr: SocketAddr) -> Vec<(&'static str, String)> {
    let base_url = format!("http://{addr}");
    vec![
        ("ANTHROPIC_BASE_URL", base_url.clone()),
        ("OPENAI_BASE_URL", format!("{base_url}/v1")),
        ("GOOGLE_GEMINI_BASE_URL", base_url.clone()),
        ("TT_PROXY_PORT", addr.port().to_string()),
        ("TT_PROXY_STATUS_URL", format!("{base_url}/__tt/status")),
    ]
}

/// Map a child [`ExitStatus`] to a POSIX process exit code (`128 + signal` when
/// terminated by a Unix signal).
#[must_use]
pub fn exit_code_from_status(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}

/// Outcome returned by [`run_with_config`] for callers and integration tests.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub exit_code: i32,
    pub duration_secs: f64,
    pub listen_addr: SocketAddr,
    pub rollup: Rollup,
    pub session_log_path: PathBuf,
    pub trace_path: Option<PathBuf>,
}

impl RunOutcome {
    /// Build a strictly value-free [`RunSummaryJson`] snapshot for `--summary-json`.
    #[must_use]
    pub fn summary_json(&self) -> RunSummaryJson {
        build_run_summary_json(
            &self.rollup,
            self.exit_code,
            self.duration_secs,
            self.trace_path.as_deref(),
        )
    }
}

/// Write a strictly value-free [`RunSummaryJson`] file to `path`, creating
/// parent directories as needed.
pub fn write_summary_json(path: &Path, summary: &RunSummaryJson) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "create parent directories for --summary-json {}",
                    path.display()
                )
            })?;
        }
    }
    let mut rendered = serde_json::to_string_pretty(summary).context("serialize RunSummaryJson")?;
    rendered.push('\n');
    std::fs::write(path, rendered)
        .with_context(|| format!("write --summary-json to {}", path.display()))
}

/// Launch an ephemeral loopback proxy with `config`, execute `command` with
/// child-scoped proxy env vars and inherited stdin/stdout/stderr, cleanly shut
/// down the proxy on child exit, and optionally print the session summary to
/// stderr.
pub async fn run_with_config(
    config: Config,
    command: &[String],
    print_summary_to_stderr: bool,
) -> Result<RunOutcome> {
    run_with_config_and_summary(config, command, print_summary_to_stderr, None).await
}

/// Variant of [`run_with_config`] that also writes a strictly value-free
/// [`RunSummaryJson`] file to `summary_json_path` on session exit (prior to
/// propagating any non-zero child exit code).
pub async fn run_with_config_and_summary(
    mut config: Config,
    command: &[String],
    print_summary_to_stderr: bool,
    summary_json_path: Option<&Path>,
) -> Result<RunOutcome> {
    let (program, args) = command
        .split_first()
        .context("missing command to execute (usage: tt proxy run -- <COMMAND> [ARGS...])")?;
    if program.trim().is_empty() {
        bail!("command name must not be empty");
    }

    if config.mode.contract().credential_policy == CredentialPolicy::TokenTrimmer
        && config.tt_api_key.is_none()
    {
        bail!(
            "--mode gateway requires a key — run `tt login --token <KEY>`, \
             pass --tt-api-key, or set TT_API_KEY"
        );
    }
    config
        .validate_session_budget()
        .map_err(anyhow::Error::msg)?;
    config
        .validate_identity_boundary()
        .map_err(anyhow::Error::msg)?;

    let session_budget_usd = config.session_budget_usd;
    let show_prefix_diff = config.show_prefix_diff;
    let hud = HudConfig::from_config(&config);

    // Disable inline HUD redraws while the child process owns the TTY.
    config.no_tui = true;

    let started = Instant::now();
    let bound = spawn_bound(config)
        .await
        .context("start ephemeral tt proxy listener")?;
    let listen_addr = bound.addr();
    let log = bound.log().clone();

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    for (key, value) in child_env_vars(listen_addr) {
        cmd.env(key, value);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            let _ = bound.shutdown_with_timeout(SHUTDOWN_DRAIN_TIMEOUT).await;
            return Err(err).with_context(|| format!("failed to spawn command '{program}'"));
        }
    };

    let status = wait_for_child_with_signals(&mut child).await;
    let _ = bound.shutdown_with_timeout(SHUTDOWN_DRAIN_TIMEOUT).await;
    let duration_secs = started.elapsed().as_secs_f64();
    let status = status?;
    let exit_code = exit_code_from_status(status);
    let rollup = log.snapshot();
    let trace_path = log.trace_path().map(Path::to_path_buf);

    let outcome = RunOutcome {
        exit_code,
        duration_secs,
        listen_addr,
        rollup,
        session_log_path: log.path().to_path_buf(),
        trace_path,
    };

    if let Some(summary_path) = summary_json_path {
        write_summary_json(summary_path, &outcome.summary_json())?;
    }

    if print_summary_to_stderr {
        tui::print_summary(&outcome.rollup, log.path(), session_budget_usd);
        if show_prefix_diff {
            if let Some(diff_block) = tui::format_prefix_diff_block(&outcome.rollup, hud) {
                let mut stderr = std::io::stderr().lock();
                let _ = writeln!(stderr, "{diff_block}");
                let _ = stderr.flush();
            }
        }
    }

    Ok(outcome)
}

async fn wait_for_child_with_signals(child: &mut Child) -> Result<ExitStatus> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};

        let mut sigint = signal(SignalKind::interrupt()).context("install SIGINT handler")?;
        let mut sigterm = signal(SignalKind::terminate()).context("install SIGTERM handler")?;
        let stdin_is_tty = std::io::stdin().is_terminal();

        loop {
            tokio::select! {
                res = child.wait() => {
                    return res.context("wait for wrapped child process");
                }
                _ = sigint.recv() => {
                    // When attached to a TTY, the terminal driver already
                    // delivers SIGINT to the entire foreground process group
                    // (including the child), so forwarding another SIGINT
                    // would double-signal interactive agents like Claude Code.
                    // In non-TTY/scripted runs, forward SIGINT explicitly.
                    if !stdin_is_tty {
                        if let Some(pid) = child.id() {
                            forward_unix_signal(pid, "INT").await;
                        }
                    }
                }
                _ = sigterm.recv() => {
                    if let Some(pid) = child.id() {
                        if !forward_unix_signal(pid, "TERM").await {
                            let _ = child.start_kill();
                        }
                    }
                }
            }
        }
    }

    #[cfg(not(unix))]
    {
        loop {
            tokio::select! {
                res = child.wait() => {
                    return res.context("wait for wrapped child process");
                }
                _ = tokio::signal::ctrl_c() => {}
            }
        }
    }
}

#[cfg(unix)]
async fn forward_unix_signal(pid: u32, signal_name: &str) -> bool {
    Command::new("kill")
        .args(["-s", signal_name, &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    #[test]
    fn resolve_run_mode_defaults_to_bypass_without_key_and_gateway_with_key() {
        assert_eq!(resolve_run_mode(None, false), Mode::Bypass);
        assert_eq!(resolve_run_mode(None, true), Mode::Gateway);
        assert_eq!(resolve_run_mode(Some(Mode::Bypass), true), Mode::Bypass);
        assert_eq!(resolve_run_mode(Some(Mode::Gateway), false), Mode::Gateway);
        assert_eq!(resolve_run_mode(Some(Mode::Hybrid), false), Mode::Hybrid);
    }

    #[test]
    fn child_env_vars_match_proxy_env_conventions_for_ipv4_and_ipv6() {
        let v4 = child_env_vars(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 41234));
        assert_eq!(
            v4,
            vec![
                ("ANTHROPIC_BASE_URL", "http://127.0.0.1:41234".to_string()),
                ("OPENAI_BASE_URL", "http://127.0.0.1:41234/v1".to_string()),
                (
                    "GOOGLE_GEMINI_BASE_URL",
                    "http://127.0.0.1:41234".to_string()
                ),
                ("TT_PROXY_PORT", "41234".to_string()),
                (
                    "TT_PROXY_STATUS_URL",
                    "http://127.0.0.1:41234/__tt/status".to_string()
                ),
            ]
        );

        let v6 = child_env_vars(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 45678));
        assert_eq!(v6[0].1, "http://[::1]:45678");
        assert_eq!(v6[1].1, "http://[::1]:45678/v1");
        assert_eq!(v6[2].1, "http://[::1]:45678");
        assert_eq!(v6[3].1, "45678");
        assert_eq!(v6[4].1, "http://[::1]:45678/__tt/status");
    }

    #[tokio::test]
    async fn run_with_config_rejects_gateway_without_key_and_non_loopback_hybrid() {
        let tmp = tempfile::tempdir().unwrap();
        let cmd = vec!["true".to_string()];

        let gw_cfg = Config::build(
            0,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Mode::Gateway,
            None,
            true,
            true,
            Some(tmp.path().to_path_buf()),
        );
        let gw_err = run_with_config(gw_cfg, &cmd, false).await.unwrap_err();
        assert!(
            gw_err.to_string().contains("--mode gateway requires a key"),
            "err = {gw_err}"
        );

        let mut hybrid_cfg = Config::build(
            0,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Mode::Hybrid,
            None,
            true,
            true,
            Some(tmp.path().to_path_buf()),
        );
        hybrid_cfg.gateway_base_url = "https://api.tokentrimmer.com".into();
        let hybrid_err = run_with_config(hybrid_cfg, &cmd, false).await.unwrap_err();
        assert!(
            hybrid_err.to_string().contains("loopback --tt-api-base"),
            "err = {hybrid_err}"
        );
    }
}
