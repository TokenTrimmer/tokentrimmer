//! `tt proxy env` - emit shell commands to point Claude Code, Codex CLI,
//! Gemini CLI, and local SDKs at a loopback `tt proxy` listener.
//!
//! Usage:
//! - POSIX (`sh` / `bash` / `zsh`): `eval "$(tt proxy env)"`
//! - Fish: `tt proxy env --shell fish | source`
//! - PowerShell: `Invoke-Expression (tt proxy env --shell powershell)`
//! - Windows `cmd.exe`: `for /f "delims=" %i in ('tt proxy env --shell cmd') do %i`

use anyhow::{bail, Result};
use clap::ValueEnum;

use crate::proxy::status::{
    format_url_host, is_loopback_host, DEFAULT_STATUS_HOST, DEFAULT_STATUS_PORT,
};

/// Default loopback host emitted by `tt proxy env`.
pub const DEFAULT_ENV_HOST: &str = DEFAULT_STATUS_HOST;

/// Default loopback port emitted by `tt proxy env` (matching `tt proxy --port`).
pub const DEFAULT_ENV_PORT: u16 = DEFAULT_STATUS_PORT;

const ENV_VARS: [&str; 3] = [
    "ANTHROPIC_BASE_URL",
    "OPENAI_BASE_URL",
    "GOOGLE_GEMINI_BASE_URL",
];

/// Target shell syntax for `tt proxy env`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EnvShell {
    /// POSIX `sh` (`export VAR='...'` / `unset VAR`).
    Sh,
    /// GNU Bash (`export VAR='...'` / `unset VAR`).
    Bash,
    /// Zsh (`export VAR='...'` / `unset VAR`).
    Zsh,
    /// Fish (`set -gx VAR '...'` / `set -e VAR`).
    Fish,
    /// PowerShell (`$env:VAR = '...'` / `Remove-Item Env:VAR ...`).
    Powershell,
    /// Windows `cmd.exe` (`set VAR=...` / `set VAR=`).
    Cmd,
}

/// Render shell statements that export (or unset when `unset == true`)
/// `ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL`, and `GOOGLE_GEMINI_BASE_URL` for a
/// loopback `tt proxy` endpoint.
///
/// Rejects any non-loopback or shell-injection `host` value via
/// [`is_loopback_host`].
pub fn render_proxy_env(shell: EnvShell, host: &str, port: u16, unset: bool) -> Result<String> {
    if host.chars().any(char::is_control) || !is_loopback_host(host) {
        bail!(
            "refusing to emit proxy env for non-loopback or invalid host '{host}' (loopback host required, e.g. 127.0.0.1, localhost, or ::1)"
        );
    }

    let formatted_host = format_url_host(host);
    let base_url = format!("http://{formatted_host}:{port}");
    let openai_url = format!("{base_url}/v1");
    let pairs = [
        ("ANTHROPIC_BASE_URL", base_url.as_str()),
        ("OPENAI_BASE_URL", openai_url.as_str()),
        ("GOOGLE_GEMINI_BASE_URL", base_url.as_str()),
    ];

    let mut out = String::new();
    if unset {
        for var in ENV_VARS {
            match shell {
                EnvShell::Sh | EnvShell::Bash | EnvShell::Zsh => {
                    out.push_str(&format!("unset {var}\n"));
                }
                EnvShell::Fish => {
                    out.push_str(&format!("set -e {var}\n"));
                }
                EnvShell::Powershell => {
                    out.push_str(&format!(
                        "Remove-Item Env:{var} -ErrorAction SilentlyContinue\n"
                    ));
                }
                EnvShell::Cmd => {
                    out.push_str(&format!("set {var}=\n"));
                }
            }
        }
    } else {
        for (var, val) in pairs {
            match shell {
                EnvShell::Sh | EnvShell::Bash | EnvShell::Zsh => {
                    out.push_str(&format!("export {var}='{val}'\n"));
                }
                EnvShell::Fish => {
                    out.push_str(&format!("set -gx {var} '{val}'\n"));
                }
                EnvShell::Powershell => {
                    out.push_str(&format!("$env:{var} = '{val}'\n"));
                }
                EnvShell::Cmd => {
                    out.push_str(&format!("set {var}={val}\n"));
                }
            }
        }
    }

    Ok(out)
}

/// CLI entrypoint for `tt proxy env`: prints the rendered shell commands to
/// stdout with no extra prose so `eval "$(tt proxy env)"` executes cleanly.
pub fn run_env(shell: EnvShell, host: &str, port: u16, unset: bool) -> Result<()> {
    let rendered = render_proxy_env(shell, host, port, unset)?;
    print!("{rendered}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_shell_value_enum_parses_all_six_shells() {
        assert_eq!(EnvShell::from_str("sh", true), Ok(EnvShell::Sh));
        assert_eq!(EnvShell::from_str("bash", true), Ok(EnvShell::Bash));
        assert_eq!(EnvShell::from_str("zsh", true), Ok(EnvShell::Zsh));
        assert_eq!(EnvShell::from_str("fish", true), Ok(EnvShell::Fish));
        assert_eq!(
            EnvShell::from_str("powershell", true),
            Ok(EnvShell::Powershell)
        );
        assert_eq!(EnvShell::from_str("cmd", true), Ok(EnvShell::Cmd));
        assert!(EnvShell::from_str("nushell", true).is_err());
    }

    #[test]
    fn render_proxy_env_sets_exact_provider_urls_for_all_six_shells() {
        for shell in [EnvShell::Sh, EnvShell::Bash, EnvShell::Zsh] {
            let out = render_proxy_env(shell, "127.0.0.1", 31415, false).unwrap();
            assert_eq!(
                out,
                "export ANTHROPIC_BASE_URL='http://127.0.0.1:31415'\n\
                 export OPENAI_BASE_URL='http://127.0.0.1:31415/v1'\n\
                 export GOOGLE_GEMINI_BASE_URL='http://127.0.0.1:31415'\n",
                "shell={shell:?}"
            );
        }

        let fish = render_proxy_env(EnvShell::Fish, "127.0.0.1", 31415, false).unwrap();
        assert_eq!(
            fish,
            "set -gx ANTHROPIC_BASE_URL 'http://127.0.0.1:31415'\n\
             set -gx OPENAI_BASE_URL 'http://127.0.0.1:31415/v1'\n\
             set -gx GOOGLE_GEMINI_BASE_URL 'http://127.0.0.1:31415'\n"
        );

        let ps = render_proxy_env(EnvShell::Powershell, "127.0.0.1", 31415, false).unwrap();
        assert_eq!(
            ps,
            "$env:ANTHROPIC_BASE_URL = 'http://127.0.0.1:31415'\n\
             $env:OPENAI_BASE_URL = 'http://127.0.0.1:31415/v1'\n\
             $env:GOOGLE_GEMINI_BASE_URL = 'http://127.0.0.1:31415'\n"
        );

        let cmd = render_proxy_env(EnvShell::Cmd, "127.0.0.1", 31415, false).unwrap();
        assert_eq!(
            cmd,
            "set ANTHROPIC_BASE_URL=http://127.0.0.1:31415\n\
             set OPENAI_BASE_URL=http://127.0.0.1:31415/v1\n\
             set GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:31415\n"
        );
    }

    #[test]
    fn render_proxy_env_unset_supports_all_six_shells() {
        for shell in [EnvShell::Sh, EnvShell::Bash, EnvShell::Zsh] {
            let out = render_proxy_env(shell, "127.0.0.1", 31415, true).unwrap();
            assert_eq!(
                out,
                "unset ANTHROPIC_BASE_URL\n\
                 unset OPENAI_BASE_URL\n\
                 unset GOOGLE_GEMINI_BASE_URL\n",
                "shell={shell:?}"
            );
        }

        let fish = render_proxy_env(EnvShell::Fish, "127.0.0.1", 31415, true).unwrap();
        assert_eq!(
            fish,
            "set -e ANTHROPIC_BASE_URL\n\
             set -e OPENAI_BASE_URL\n\
             set -e GOOGLE_GEMINI_BASE_URL\n"
        );

        let ps = render_proxy_env(EnvShell::Powershell, "127.0.0.1", 31415, true).unwrap();
        assert_eq!(
            ps,
            "Remove-Item Env:ANTHROPIC_BASE_URL -ErrorAction SilentlyContinue\n\
             Remove-Item Env:OPENAI_BASE_URL -ErrorAction SilentlyContinue\n\
             Remove-Item Env:GOOGLE_GEMINI_BASE_URL -ErrorAction SilentlyContinue\n"
        );

        let cmd = render_proxy_env(EnvShell::Cmd, "127.0.0.1", 31415, true).unwrap();
        assert_eq!(
            cmd,
            "set ANTHROPIC_BASE_URL=\n\
             set OPENAI_BASE_URL=\n\
             set GOOGLE_GEMINI_BASE_URL=\n"
        );
    }

    #[test]
    fn render_proxy_env_brackets_ipv6_loopback_and_normalizes_localhost() {
        for host in ["::1", "[::1]", "0:0:0:0:0:0:0:1"] {
            let out = render_proxy_env(EnvShell::Zsh, host, 4040, false).unwrap();
            assert_eq!(
                out,
                "export ANTHROPIC_BASE_URL='http://[::1]:4040'\n\
                 export OPENAI_BASE_URL='http://[::1]:4040/v1'\n\
                 export GOOGLE_GEMINI_BASE_URL='http://[::1]:4040'\n",
                "host={host:?}"
            );
        }

        let localhost = render_proxy_env(EnvShell::Bash, "LOCALHOST", 31415, false).unwrap();
        assert!(localhost.contains("export ANTHROPIC_BASE_URL='http://localhost:31415'\n"));
        assert!(localhost.contains("export OPENAI_BASE_URL='http://localhost:31415/v1'\n"));
        assert!(localhost.contains("export GOOGLE_GEMINI_BASE_URL='http://localhost:31415'\n"));
    }

    #[test]
    fn render_proxy_env_rejects_non_loopback_and_shell_injection_hosts() {
        let hostile_hosts = [
            "",
            "   ",
            "0.0.0.0",
            "::",
            "192.168.1.5",
            "169.254.169.254",
            "example.com",
            "localhost.evil.com",
            "http://127.0.0.1",
            "127.0.0.1; rm -rf /",
            "127.0.0.1' && id #",
            "localhost$(whoami)",
            "localhost`id`",
            "localhost\necho pwned",
            "localhost\r\nid",
            "\nlocalhost",
            "127.0.0.1\0",
            "[::1]; whoami",
        ];

        for host in hostile_hosts {
            for unset in [false, true] {
                let err = render_proxy_env(EnvShell::Sh, host, 31415, unset)
                    .expect_err(&format!("host={host:?} unset={unset} must be rejected"));
                assert!(
                    err.to_string().contains("loopback"),
                    "unexpected error for {host:?}: {err}"
                );
            }
        }
    }
}
