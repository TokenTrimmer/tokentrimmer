//! `tt mcp install` — autowire an MCP client's config file to launch
//! TokenTrimmer's MCP server.
//!
//! Registering the `tokentrimmer` MCP server in a client (Claude Desktop,
//! Claude Code, Cursor, Codex CLI, VS Code, Windsurf) is otherwise a manual
//! JSON/TOML paste. This module locates the client's config file per-OS,
//! injects (or overwrites just) the `tokentrimmer` server entry carrying the
//! resolved API key via `TT_API_KEY`/`TT_API_BASE` env resolution, backs up
//! the prior file, and pretty-prints the merged result.
//!
//! The pure pieces — path resolution, entry construction, and JSON/TOML merge —
//! are split out (and unit-tested) so the disk-touching orchestration stays thin.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use serde_json::{json, Map, Value};

use crate::context;
use crate::ui;

/// A supported MCP client target (a single, concrete client — `all` is expanded
/// by the caller into the full set before reaching this module).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpClient {
    /// Anthropic's Claude Desktop app.
    ClaudeDesktop,
    /// The Claude Code CLI (`~/.claude.json` user scope).
    ClaudeCode,
    /// Cursor's global MCP config (`~/.cursor/mcp.json`).
    Cursor,
    /// OpenAI Codex CLI (`~/.codex/config.toml`).
    Codex,
    /// Visual Studio Code workspace MCP config (`.vscode/mcp.json`).
    VsCode,
    /// Windsurf global MCP config (`~/.codeium/windsurf/mcp_config.json`).
    Windsurf,
}

impl McpClient {
    /// All supported concrete MCP clients in canonical order.
    pub const ALL: &'static [McpClient] = &[
        McpClient::ClaudeDesktop,
        McpClient::ClaudeCode,
        McpClient::Cursor,
        McpClient::Codex,
        McpClient::VsCode,
        McpClient::Windsurf,
    ];

    /// Human-facing name for summaries.
    #[must_use]
    pub fn display_name(self) -> &'static str {
        match self {
            McpClient::ClaudeDesktop => "Claude Desktop",
            McpClient::ClaudeCode => "Claude Code",
            McpClient::Cursor => "Cursor",
            McpClient::Codex => "Codex CLI",
            McpClient::VsCode => "VS Code",
            McpClient::Windsurf => "Windsurf",
        }
    }

    /// CLI `--client` flag value for fix hints.
    #[must_use]
    pub fn cli_slug(self) -> &'static str {
        match self {
            McpClient::ClaudeDesktop => "claude-desktop",
            McpClient::ClaudeCode => "claude-code",
            McpClient::Cursor => "cursor",
            McpClient::Codex => "codex",
            McpClient::VsCode => "vscode",
            McpClient::Windsurf => "windsurf",
        }
    }
}

/// Resolve the config-file path for `client` given an OS string, home dir, and
/// (Windows) `%APPDATA%`. Pure/testable — the real caller passes
/// `std::env::consts::OS`, `dirs::home_dir()`, and `$APPDATA`.
///
/// Returns `None` only when the platform needs a value that wasn't supplied
/// (Windows Claude Desktop without `%APPDATA%`).
#[must_use]
pub fn config_path_for(
    client: McpClient,
    os: &str,
    home: &Path,
    appdata: Option<&Path>,
) -> Option<PathBuf> {
    match client {
        // Claude Desktop stores its config in the per-OS app-support dir.
        McpClient::ClaudeDesktop => match os {
            "macos" => {
                Some(home.join("Library/Application Support/Claude/claude_desktop_config.json"))
            }
            "windows" => appdata.map(|a| a.join("Claude").join("claude_desktop_config.json")),
            // Linux + any other unix: XDG-style ~/.config.
            _ => Some(home.join(".config/Claude/claude_desktop_config.json")),
        },
        // Claude Code's user-scope MCP servers live in ~/.claude.json.
        McpClient::ClaudeCode => Some(home.join(".claude.json")),
        // Cursor's documented global MCP config.
        McpClient::Cursor => Some(home.join(".cursor/mcp.json")),
        // OpenAI Codex CLI global TOML config.
        McpClient::Codex => Some(home.join(".codex/config.toml")),
        // VS Code workspace-local MCP config.
        McpClient::VsCode => Some(PathBuf::from(".vscode/mcp.json")),
        // Windsurf global MCP config.
        McpClient::Windsurf => Some(home.join(".codeium/windsurf/mcp_config.json")),
    }
}

/// Check whether `contents` already registers a `tokentrimmer` MCP server for
/// `client` (handling JSON `mcpServers`, VS Code JSON `servers`, and Codex
/// TOML `[mcp_servers.tokentrimmer]`).
#[must_use]
pub fn is_tokentrimmer_configured(client: McpClient, contents: &str) -> bool {
    match client {
        McpClient::ClaudeDesktop
        | McpClient::ClaudeCode
        | McpClient::Cursor
        | McpClient::Windsurf => serde_json::from_str::<Value>(contents)
            .ok()
            .and_then(|val| val.get("mcpServers")?.get("tokentrimmer").cloned())
            .is_some(),
        McpClient::VsCode => serde_json::from_str::<Value>(contents)
            .ok()
            .and_then(|val| val.get("servers")?.get("tokentrimmer").cloned())
            .is_some(),
        McpClient::Codex => toml::from_str::<toml::Table>(contents)
            .ok()
            .and_then(|tbl| {
                tbl.get("mcp_servers")?
                    .as_table()?
                    .get("tokentrimmer")
                    .cloned()
            })
            .is_some(),
    }
}

fn normalize_opt_key(key: Option<&str>) -> Option<&str> {
    key.map(str::trim).filter(|k| !k.is_empty())
}

/// Build the standard `tokentrimmer` server entry (`mcpServers` JSON clients:
/// Claude Desktop, Claude Code, Cursor, Windsurf). When `key` is `Some`, it
/// rides in `env.TT_API_KEY` (kept out of the process arg list); when `None`
/// (zero-API-key local mode), writes `args: ["mcp", "--local-only"]` and omits
/// empty `TT_API_KEY` cleanly. `base` is written as `TT_API_BASE` only when
/// non-default.
#[must_use]
pub fn build_server_entry(command: &str, key: Option<&str>, base: Option<&str>) -> Value {
    let key = normalize_opt_key(key);
    let mut env = Map::new();
    if let Some(k) = key {
        env.insert("TT_API_KEY".to_string(), Value::String(k.to_string()));
    }
    if let Some(b) = base {
        env.insert("TT_API_BASE".to_string(), Value::String(b.to_string()));
    }
    let args = if key.is_some() {
        json!(["mcp"])
    } else {
        json!(["mcp", "--local-only"])
    };
    let mut entry = Map::new();
    entry.insert("command".to_string(), Value::String(command.to_string()));
    entry.insert("args".to_string(), args);
    if !env.is_empty() {
        entry.insert("env".to_string(), Value::Object(env));
    }
    Value::Object(entry)
}

/// Build the VS Code `.vscode/mcp.json` server entry (uses `"type": "stdio"`
/// under `"servers.tokentrimmer"`). Supports zero-API-key local mode when `key`
/// is `None` (`args: ["mcp", "--local-only"]`, no empty `TT_API_KEY`).
#[must_use]
pub fn build_vscode_server_entry(command: &str, key: Option<&str>, base: Option<&str>) -> Value {
    let key = normalize_opt_key(key);
    let mut env = Map::new();
    if let Some(k) = key {
        env.insert("TT_API_KEY".to_string(), Value::String(k.to_string()));
    }
    if let Some(b) = base {
        env.insert("TT_API_BASE".to_string(), Value::String(b.to_string()));
    }
    let args = if key.is_some() {
        json!(["mcp"])
    } else {
        json!(["mcp", "--local-only"])
    };
    let mut entry = Map::new();
    entry.insert("type".to_string(), Value::String("stdio".to_string()));
    entry.insert("command".to_string(), Value::String(command.to_string()));
    entry.insert("args".to_string(), args);
    if !env.is_empty() {
        entry.insert("env".to_string(), Value::Object(env));
    }
    Value::Object(entry)
}

/// Build the Codex CLI `~/.codex/config.toml` `[mcp_servers.tokentrimmer]`
/// table entry (`command`, `args`, and optional `[mcp_servers.tokentrimmer.env]`).
/// Supports zero-API-key local mode when `key` is `None`.
#[must_use]
pub fn build_codex_server_entry(
    command: &str,
    key: Option<&str>,
    base: Option<&str>,
) -> toml::Table {
    let key = normalize_opt_key(key);
    let mut env = toml::Table::new();
    if let Some(k) = key {
        env.insert("TT_API_KEY".to_string(), toml::Value::String(k.to_string()));
    }
    if let Some(b) = base {
        env.insert(
            "TT_API_BASE".to_string(),
            toml::Value::String(b.to_string()),
        );
    }
    let args = if key.is_some() {
        vec![toml::Value::String("mcp".to_string())]
    } else {
        vec![
            toml::Value::String("mcp".to_string()),
            toml::Value::String("--local-only".to_string()),
        ]
    };
    let mut entry = toml::Table::new();
    entry.insert(
        "command".to_string(),
        toml::Value::String(command.to_string()),
    );
    entry.insert("args".to_string(), toml::Value::Array(args));
    if !env.is_empty() {
        entry.insert("env".to_string(), toml::Value::Table(env));
    }
    entry
}

/// Parse a JSON client's existing config text. Empty/whitespace becomes an
/// empty object; malformed JSON is a hard, clearly-labelled error (so we never
/// clobber a file we can't understand).
pub fn parse_existing(contents: &str) -> anyhow::Result<Value> {
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_str(trimmed).context("existing config is not valid JSON")
}

/// Parse a TOML client's existing config text (Codex `~/.codex/config.toml`).
/// Empty/whitespace becomes an empty table; malformed TOML errors cleanly so we
/// never clobber an unparseable file.
pub fn parse_existing_toml(contents: &str) -> anyhow::Result<toml::Table> {
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        return Ok(toml::Table::new());
    }
    toml::from_str::<toml::Table>(trimmed).context("existing config is not valid TOML")
}

fn merge_json_servers_key(
    existing: Value,
    servers_key: &str,
    entry: Value,
) -> anyhow::Result<Value> {
    let mut root = match existing {
        Value::Null => Map::new(),
        Value::Object(m) => m,
        _ => anyhow::bail!("config root must be a JSON object"),
    };
    let servers = root
        .entry(servers_key.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let servers_map = servers
        .as_object_mut()
        .with_context(|| format!("`{servers_key}` in the existing config is not a JSON object"))?;
    servers_map.insert("tokentrimmer".to_string(), entry);
    Ok(Value::Object(root))
}

/// Merge `entry` into `existing` as `mcpServers.tokentrimmer`, preserving every
/// other server and unrelated root key. Overwrites only the `tokentrimmer`
/// slot. Errors if the root — or an existing `mcpServers` — isn't an object.
pub fn merge_config(existing: Value, entry: Value) -> anyhow::Result<Value> {
    merge_json_servers_key(existing, "mcpServers", entry)
}

/// Merge `entry` into `existing` as `servers.tokentrimmer` (VS Code MCP
/// schema), preserving every other server and unrelated root key (e.g.
/// `inputs`). Errors if the root — or an existing `servers` — isn't an object.
pub fn merge_vscode_config(existing: Value, entry: Value) -> anyhow::Result<Value> {
    merge_json_servers_key(existing, "servers", entry)
}

/// Merge `entry` into `existing` as `[mcp_servers.tokentrimmer]` (Codex CLI
/// TOML schema), preserving all other sections and keys. Overwrites only the
/// `tokentrimmer` table. Errors if an existing `mcp_servers` isn't a table.
pub fn merge_codex_config(
    mut existing: toml::Table,
    entry: toml::Table,
) -> anyhow::Result<toml::Table> {
    let servers = existing
        .entry("mcp_servers".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let servers_table = servers
        .as_table_mut()
        .context("`mcp_servers` in the existing config is not a TOML table")?;
    servers_table.insert("tokentrimmer".to_string(), toml::Value::Table(entry));
    Ok(existing)
}

/// Sibling backup path: `<name>.<UTC-timestamp>.bak` (never clobbers a prior
/// backup, unlike a fixed `.bak`).
fn backup_path(path: &Path) -> PathBuf {
    let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.json");
    path.with_file_name(format!("{name}.{ts}.bak"))
}

/// Rendered/merged config representation across JSON and TOML MCP clients.
#[derive(Debug)]
enum MergedConfig {
    JsonMcp(Value),
    JsonVsCode(Value),
    TomlCodex(toml::Table),
}

impl MergedConfig {
    fn render(&self) -> anyhow::Result<String> {
        let mut rendered = match self {
            MergedConfig::JsonMcp(v) | MergedConfig::JsonVsCode(v) => {
                serde_json::to_string_pretty(v)?
            }
            MergedConfig::TomlCodex(tbl) => toml::to_string_pretty(tbl)?,
        };
        if !rendered.ends_with('\n') {
            rendered.push('\n');
        }
        Ok(rendered)
    }

    fn render_for_display(&self, reveal: bool, masked_key: &str) -> anyhow::Result<String> {
        match self {
            MergedConfig::JsonMcp(v) => {
                let shown = if reveal {
                    v.clone()
                } else {
                    merged_for_display(v, masked_key)
                };
                Ok(serde_json::to_string_pretty(&shown)?)
            }
            MergedConfig::JsonVsCode(v) => {
                let shown = if reveal {
                    v.clone()
                } else {
                    merged_vscode_for_display(v, masked_key)
                };
                Ok(serde_json::to_string_pretty(&shown)?)
            }
            MergedConfig::TomlCodex(tbl) => {
                let shown = if reveal {
                    tbl.clone()
                } else {
                    merged_codex_for_display(tbl, masked_key)
                };
                Ok(toml::to_string_pretty(&shown)?)
            }
        }
    }
}

/// Outcome of installing into one JSON `mcpServers` client's config.
#[cfg(test)]
#[derive(Debug)]
struct InstallOutcome {
    #[allow(dead_code)]
    path: PathBuf,
    backup: Option<PathBuf>,
    created: bool,
    merged: Value,
}

/// Outcome of installing into any supported client's config (JSON or TOML).
#[derive(Debug)]
struct ClientInstallOutcome {
    path: PathBuf,
    backup: Option<PathBuf>,
    created: bool,
    merged: MergedConfig,
}

fn write_with_backup(
    path: &Path,
    existed: bool,
    rendered: &str,
    dry_run: bool,
) -> anyhow::Result<Option<PathBuf>> {
    if dry_run {
        return Ok(None);
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
    }
    let backup = if existed {
        let bak = backup_path(path);
        std::fs::copy(path, &bak)
            .with_context(|| format!("back up {} to {}", path.display(), bak.display()))?;
        Some(bak)
    } else {
        None
    };
    std::fs::write(path, rendered.as_bytes())
        .with_context(|| format!("write {}", path.display()))?;
    Ok(backup)
}

/// Read → parse → merge → (unless `dry_run`) back up + write one JSON
/// `mcpServers` client's config. Retained for unit-test coverage of the core
/// JSON path.
#[cfg(test)]
fn install_one(path: &Path, entry: &Value, dry_run: bool) -> anyhow::Result<InstallOutcome> {
    let existed = path.exists();

    let existing = if existed {
        let contents =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        parse_existing(&contents).with_context(|| format!("parse {}", path.display()))?
    } else {
        Value::Object(Map::new())
    };

    let merged = merge_config(existing, entry.clone())?;
    let mut rendered = serde_json::to_string_pretty(&merged)?;
    rendered.push('\n');
    let backup = write_with_backup(path, existed, &rendered, dry_run)?;

    Ok(InstallOutcome {
        path: path.to_path_buf(),
        backup,
        created: !existed,
        merged,
    })
}

/// Read → parse → merge → (unless `dry_run`) back up + write one client's
/// config in that client's native schema (JSON `mcpServers`, VS Code JSON
/// `servers`, or Codex TOML `mcp_servers`).
fn install_one_for_client(
    client: McpClient,
    path: &Path,
    command: &str,
    key: Option<&str>,
    base: Option<&str>,
    dry_run: bool,
) -> anyhow::Result<ClientInstallOutcome> {
    let existed = path.exists();
    let contents = if existed {
        Some(std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?)
    } else {
        None
    };

    let merged = match client {
        McpClient::ClaudeDesktop
        | McpClient::ClaudeCode
        | McpClient::Cursor
        | McpClient::Windsurf => {
            let existing = match contents.as_deref() {
                Some(raw) => {
                    parse_existing(raw).with_context(|| format!("parse {}", path.display()))?
                }
                None => Value::Object(Map::new()),
            };
            let entry = build_server_entry(command, key, base);
            MergedConfig::JsonMcp(merge_config(existing, entry)?)
        }
        McpClient::VsCode => {
            let existing = match contents.as_deref() {
                Some(raw) => {
                    parse_existing(raw).with_context(|| format!("parse {}", path.display()))?
                }
                None => Value::Object(Map::new()),
            };
            let entry = build_vscode_server_entry(command, key, base);
            MergedConfig::JsonVsCode(merge_vscode_config(existing, entry)?)
        }
        McpClient::Codex => {
            let existing = match contents.as_deref() {
                Some(raw) => {
                    parse_existing_toml(raw).with_context(|| format!("parse {}", path.display()))?
                }
                None => toml::Table::new(),
            };
            let entry = build_codex_server_entry(command, key, base);
            MergedConfig::TomlCodex(merge_codex_config(existing, entry)?)
        }
    };

    let rendered = merged.render()?;
    let backup = write_with_backup(path, existed, &rendered, dry_run)?;

    Ok(ClientInstallOutcome {
        path: path.to_path_buf(),
        backup,
        created: !existed,
        merged,
    })
}

/// Return a copy of `merged` with the `tokentrimmer` key masked, for on-screen
/// (dry-run) display when `--reveal` was not passed.
fn merged_for_display(merged: &Value, masked_key: &str) -> Value {
    let mut v = merged.clone();
    if let Some(k) = v.pointer_mut("/mcpServers/tokentrimmer/env/TT_API_KEY") {
        *k = Value::String(masked_key.to_string());
    }
    v
}

/// Return a copy of a VS Code merged config with the `tokentrimmer` key masked.
fn merged_vscode_for_display(merged: &Value, masked_key: &str) -> Value {
    let mut v = merged.clone();
    if let Some(k) = v.pointer_mut("/servers/tokentrimmer/env/TT_API_KEY") {
        *k = Value::String(masked_key.to_string());
    }
    v
}

/// Return a copy of a Codex TOML merged config with the `tokentrimmer` key masked.
fn merged_codex_for_display(merged: &toml::Table, masked_key: &str) -> toml::Table {
    let mut tbl = merged.clone();
    if let Some(key_val) = tbl
        .get_mut("mcp_servers")
        .and_then(toml::Value::as_table_mut)
        .and_then(|s| s.get_mut("tokentrimmer"))
        .and_then(toml::Value::as_table_mut)
        .and_then(|t| t.get_mut("env"))
        .and_then(toml::Value::as_table_mut)
        .and_then(|e| e.get_mut("TT_API_KEY"))
    {
        *key_val = toml::Value::String(masked_key.to_string());
    }
    tbl
}

/// `tt mcp install` entrypoint. Resolves the key/base (same resolver as the
/// other account commands), then patches each client's config in its native
/// schema. Skips (never crashes) when a client isn't installed; for multiple
/// clients it continues past skips/errors and reports a non-zero exit only if a
/// real error occurred.
pub fn run_install(
    clients: &[McpClient],
    dry_run: bool,
    reveal: bool,
    config_path_override: Option<PathBuf>,
    tt_api_key: Option<String>,
    tt_api_base: Option<String>,
) -> anyhow::Result<()> {
    if config_path_override.is_some() && clients.len() != 1 {
        anyhow::bail!("--config-path targets a single file; use it with exactly one --client");
    }

    let ctx = context::ResolvedContext::load(tt_api_key, tt_api_base)?;
    let key: Option<&str> = ctx.api_key.as_ref().map(|s| s.expose());

    // Only pin TT_API_BASE when it isn't the built-in default, so configs track
    // the shipped default over time instead of freezing an old URL.
    let base = if ctx.base_url.trim_end_matches('/') == context::DEFAULT_BASE_URL {
        None
    } else {
        Some(ctx.base_url.as_str())
    };

    // The absolute path to *this* `tt` binary, so the client launches the same
    // one the user just ran `install` with.
    let command = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_else(|| "tt".to_string());

    let key_display = match key {
        Some(k) if reveal => k.to_string(),
        Some(k) => context::mask_key(k),
        None => "none (local-only offline mode)".to_string(),
    };

    let os = std::env::consts::OS;
    let home = dirs::home_dir();
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from);

    ui::heading("Installing the TokenTrimmer MCP server");
    println!("  {} {key_display}", ui::muted().apply_to("key:    "));
    println!("  {} {command}", ui::muted().apply_to("command:"));
    if let Some(b) = base {
        println!("  {} {b}", ui::muted().apply_to("base:   "));
    }
    if key.is_none() {
        ui::info(
            "No TT_API_KEY configured — installing in zero-key local mode (`tt mcp --local-only`). \
             Local offline tools (inspect_diff, inspect_prompt_cache, fix_prompt_cache_payload, \
             preview_cost, find_route_for, get_budget_and_cache_health) work out-of-the-box; \
             run `tt login` or add TT_API_KEY later to enable hosted gateway tools.",
        );
    }
    if dry_run {
        ui::info("dry run — no files will be written");
    }

    let mut error_count = 0usize;
    for &client in clients {
        let resolved = match config_path_override {
            Some(ref p) => Some(p.clone()),
            None if client == McpClient::VsCode => Some(PathBuf::from(".vscode/mcp.json")),
            None => home
                .as_deref()
                .and_then(|h| config_path_for(client, os, h, appdata.as_deref())),
        };
        let Some(path) = resolved else {
            ui::warn(&format!(
                "{}: could not resolve a config path on this platform; skipping.",
                client.display_name()
            ));
            continue;
        };

        // "Not installed" heuristic: for auto-detected clients, if neither the
        // config file nor its parent dir exists, the client almost certainly
        // isn't set up. Skip with a clear message instead of materialising a
        // config for an app that isn't there. (An explicit --config-path — or
        // an explicit single-target `--client vscode` in a repo without a
        // `.vscode/` directory yet — opts out and always writes.)
        let skip_missing_parent =
            config_path_override.is_none() && !(client == McpClient::VsCode && clients.len() == 1);
        if skip_missing_parent {
            let parent_exists = path.parent().is_some_and(Path::exists);
            if !parent_exists && !path.exists() {
                let where_ = path
                    .parent()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                ui::warn(&format!(
                    "{}: not detected (no config dir at {where_}); skipping. \
                     Install it first, or pass --config-path.",
                    client.display_name()
                ));
                continue;
            }
        }

        match install_one_for_client(client, &path, &command, key, base, dry_run) {
            Ok(outcome) => {
                if dry_run {
                    ui::info(&format!(
                        "{}: would update {}",
                        client.display_name(),
                        outcome.path.display()
                    ));
                    let shown = outcome.merged.render_for_display(reveal, &key_display)?;
                    println!("{shown}");
                } else {
                    ui::success(&format!(
                        "{}: registered `tokentrimmer` → {}",
                        client.display_name(),
                        outcome.path.display()
                    ));
                    if let Some(bak) = &outcome.backup {
                        ui::note(&format!("backup: {}", bak.display()));
                    } else if outcome.created {
                        ui::note("created a new config file (no prior file to back up)");
                    }
                }
            }
            Err(e) => {
                error_count += 1;
                ui::error(&format!("{}: {e:#}", client.display_name()));
            }
        }
    }

    if error_count > 0 {
        anyhow::bail!("{error_count} client(s) failed to configure");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> Value {
        build_server_entry("/usr/local/bin/tt", Some("tt_live_secret_key_123456"), None)
    }

    #[test]
    fn build_entry_shape() {
        let e = build_server_entry("/bin/tt", Some("tt_live_k"), None);
        assert_eq!(e["command"], "/bin/tt");
        assert_eq!(e["args"], json!(["mcp"]));
        assert_eq!(e["env"]["TT_API_KEY"], "tt_live_k");
        assert!(e["env"].get("TT_API_BASE").is_none());

        let e2 = build_server_entry("/bin/tt", Some("tt_live_k"), Some("https://gw.example/v1"));
        assert_eq!(e2["env"]["TT_API_BASE"], "https://gw.example/v1");
    }

    #[test]
    fn zero_key_local_mode_install_writes_local_only_and_omits_empty_api_key_for_all_clients() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Standard JSON mcpServers clients (Claude Code, Cursor, Windsurf, Claude Desktop).
        for client in [
            McpClient::ClaudeCode,
            McpClient::Cursor,
            McpClient::Windsurf,
            McpClient::ClaudeDesktop,
        ] {
            let path = dir.path().join(format!("{}.json", client.cli_slug()));
            let out = install_one_for_client(client, &path, "/bin/tt", None, None, false).unwrap();
            assert!(out.created);
            let raw = std::fs::read_to_string(&path).unwrap();
            assert!(is_tokentrimmer_configured(client, &raw));
            let val: Value = serde_json::from_str(&raw).unwrap();
            let srv = &val["mcpServers"]["tokentrimmer"];
            assert_eq!(srv["command"], "/bin/tt");
            assert_eq!(srv["args"], json!(["mcp", "--local-only"]));
            assert!(
                srv.get("env").is_none(),
                "zero-key entry must omit empty env block: {srv}"
            );
            let shown = out.merged.render_for_display(false, "none").unwrap();
            assert!(!shown.contains("TT_API_KEY"), "shown =\n{shown}");
        }

        // 2. VS Code (.vscode/mcp.json).
        let vscode_path = dir.path().join("vscode-mcp.json");
        let vs_out = install_one_for_client(
            McpClient::VsCode,
            &vscode_path,
            "/bin/tt",
            None,
            None,
            false,
        )
        .unwrap();
        let vs_raw = std::fs::read_to_string(&vscode_path).unwrap();
        assert!(is_tokentrimmer_configured(McpClient::VsCode, &vs_raw));
        let vs_val: Value = serde_json::from_str(&vs_raw).unwrap();
        let vs_srv = &vs_val["servers"]["tokentrimmer"];
        assert_eq!(vs_srv["type"], "stdio");
        assert_eq!(vs_srv["args"], json!(["mcp", "--local-only"]));
        assert!(vs_srv.get("env").is_none());
        let vs_shown = vs_out.merged.render_for_display(false, "none").unwrap();
        assert!(!vs_shown.contains("TT_API_KEY"));

        // 3. Codex CLI (~/.codex/config.toml).
        let codex_path = dir.path().join("codex.toml");
        let cx_out =
            install_one_for_client(McpClient::Codex, &codex_path, "/bin/tt", None, None, false)
                .unwrap();
        let cx_raw = std::fs::read_to_string(&codex_path).unwrap();
        assert!(is_tokentrimmer_configured(McpClient::Codex, &cx_raw));
        let cx_tbl: toml::Table = toml::from_str(&cx_raw).unwrap();
        let cx_srv = cx_tbl["mcp_servers"]["tokentrimmer"].as_table().unwrap();
        assert_eq!(cx_srv["command"].as_str(), Some("/bin/tt"));
        assert_eq!(
            cx_srv["args"].as_array().unwrap(),
            &vec![
                toml::Value::String("mcp".to_string()),
                toml::Value::String("--local-only".to_string()),
            ]
        );
        assert!(cx_srv.get("env").is_none());
        let cx_shown = cx_out.merged.render_for_display(false, "none").unwrap();
        assert!(!cx_shown.contains("TT_API_KEY"));
    }

    #[test]
    fn merge_preserves_existing_servers_and_unrelated_keys() {
        let existing = json!({
            "theme": "dark",
            "mcpServers": {
                "other": { "command": "othercmd", "args": ["x"] }
            }
        });
        let merged = merge_config(existing, entry()).unwrap();

        // Unrelated root key preserved.
        assert_eq!(merged["theme"], "dark");
        // Pre-existing server preserved untouched.
        assert_eq!(merged["mcpServers"]["other"]["command"], "othercmd");
        // Our entry injected.
        assert_eq!(
            merged["mcpServers"]["tokentrimmer"]["command"],
            "/usr/local/bin/tt"
        );
    }

    #[test]
    fn merge_overwrites_only_tokentrimmer() {
        let existing = json!({
            "mcpServers": {
                "tokentrimmer": { "command": "OLD", "args": ["stale"] },
                "keepme": { "command": "keep" }
            }
        });
        let merged = merge_config(existing, entry()).unwrap();
        // tokentrimmer replaced wholesale.
        assert_eq!(
            merged["mcpServers"]["tokentrimmer"]["command"],
            "/usr/local/bin/tt"
        );
        assert_eq!(merged["mcpServers"]["tokentrimmer"]["args"], json!(["mcp"]));
        // Sibling server untouched.
        assert_eq!(merged["mcpServers"]["keepme"]["command"], "keep");
    }

    #[test]
    fn merge_into_empty_creates_servers_map() {
        let merged = merge_config(Value::Object(Map::new()), entry()).unwrap();
        assert!(merged["mcpServers"]["tokentrimmer"].is_object());
    }

    #[test]
    fn merge_rejects_non_object_root() {
        let err = merge_config(json!([1, 2, 3]), entry()).unwrap_err();
        assert!(err.to_string().contains("root must be a JSON object"));
    }

    #[test]
    fn merge_rejects_non_object_mcpservers() {
        let existing = json!({ "mcpServers": "oops" });
        let err = merge_config(existing, entry()).unwrap_err();
        assert!(err.to_string().contains("mcpServers"));
    }

    #[test]
    fn parse_empty_is_object() {
        assert_eq!(parse_existing("").unwrap(), json!({}));
        assert_eq!(parse_existing("   \n").unwrap(), json!({}));
    }

    #[test]
    fn parse_malformed_is_handled_as_error_not_panic() {
        let err = parse_existing("{ not valid json ").unwrap_err();
        assert!(err.to_string().contains("not valid JSON"));
    }

    #[test]
    fn config_paths_per_os() {
        let home = Path::new("/home/u");
        let appdata = Path::new("C:\\Users\\u\\AppData\\Roaming");

        assert_eq!(
            config_path_for(McpClient::ClaudeDesktop, "macos", home, None).unwrap(),
            home.join("Library/Application Support/Claude/claude_desktop_config.json")
        );
        assert_eq!(
            config_path_for(McpClient::ClaudeDesktop, "linux", home, None).unwrap(),
            home.join(".config/Claude/claude_desktop_config.json")
        );
        assert_eq!(
            config_path_for(McpClient::ClaudeDesktop, "windows", home, Some(appdata)).unwrap(),
            appdata.join("Claude").join("claude_desktop_config.json")
        );
        // Windows Claude Desktop with no %APPDATA% can't be resolved.
        assert!(config_path_for(McpClient::ClaudeDesktop, "windows", home, None).is_none());

        assert_eq!(
            config_path_for(McpClient::ClaudeCode, "linux", home, None).unwrap(),
            home.join(".claude.json")
        );
        assert_eq!(
            config_path_for(McpClient::Cursor, "linux", home, None).unwrap(),
            home.join(".cursor/mcp.json")
        );
        assert_eq!(
            config_path_for(McpClient::Codex, "macos", home, None).unwrap(),
            home.join(".codex/config.toml")
        );
        assert_eq!(
            config_path_for(McpClient::VsCode, "macos", home, None).unwrap(),
            PathBuf::from(".vscode/mcp.json")
        );
        assert_eq!(
            config_path_for(McpClient::Windsurf, "macos", home, None).unwrap(),
            home.join(".codeium/windsurf/mcp_config.json")
        );
    }

    #[test]
    fn install_one_merges_preserving_others_and_backs_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude_desktop_config.json");
        std::fs::write(
            &path,
            r#"{
  "mcpServers": {
    "existing": { "command": "keep", "args": [] }
  }
}
"#,
        )
        .unwrap();

        let outcome = install_one(&path, &entry(), false).unwrap();
        assert!(!outcome.created);
        let bak = outcome.backup.expect("a backup should be made");
        assert!(bak.exists(), "backup file must exist on disk");

        // The written file must be valid JSON preserving the other server.
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written["mcpServers"]["existing"]["command"], "keep");
        assert_eq!(
            written["mcpServers"]["tokentrimmer"]["command"],
            "/usr/local/bin/tt"
        );
        // Backup preserves the ORIGINAL (no tokentrimmer key yet).
        let backed_up: Value =
            serde_json::from_str(&std::fs::read_to_string(&bak).unwrap()).unwrap();
        assert!(backed_up["mcpServers"].get("tokentrimmer").is_none());
    }

    #[test]
    fn install_one_creates_new_file_without_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("mcp.json");
        let outcome = install_one(&path, &entry(), false).unwrap();
        assert!(outcome.created);
        assert!(outcome.backup.is_none());
        assert!(path.exists());
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(written["mcpServers"]["tokentrimmer"].is_object());
    }

    #[test]
    fn install_one_dry_run_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.json");
        let outcome = install_one(&path, &entry(), true).unwrap();
        assert!(!path.exists(), "dry run must not create the file");
        assert!(outcome.merged["mcpServers"]["tokentrimmer"].is_object());
    }

    #[test]
    fn dry_run_display_masks_key() {
        let merged = merge_config(Value::Object(Map::new()), entry()).unwrap();
        let shown = merged_for_display(&merged, "tt_live_secr…");
        assert_eq!(
            shown["mcpServers"]["tokentrimmer"]["env"]["TT_API_KEY"],
            "tt_live_secr…"
        );
        // The real merged value is untouched.
        assert_eq!(
            merged["mcpServers"]["tokentrimmer"]["env"]["TT_API_KEY"],
            "tt_live_secret_key_123456"
        );
    }

    #[test]
    fn malformed_existing_file_errors_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.json");
        std::fs::write(&path, "{ this is not json").unwrap();
        let err = install_one(&path, &entry(), false).unwrap_err();
        assert!(format!("{err:#}").contains("not valid JSON"));
        // Original left intact (not clobbered).
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{ this is not json"
        );
    }

    #[test]
    fn codex_toml_creates_new_and_merges_preserving_existing_sections() {
        let dir = tempfile::tempdir().unwrap();
        let fresh_path = dir.path().join(".codex").join("config.toml");

        // 1. Dry-run creates nothing and masks the API key in rendered TOML.
        let dry = install_one_for_client(
            McpClient::Codex,
            &fresh_path,
            "tt",
            Some("tt_live_secret_codex_999"),
            Some("https://gw.example/v1"),
            true,
        )
        .unwrap();
        assert!(!fresh_path.exists(), "dry run must not write config.toml");
        assert!(dry.created);
        assert!(dry.backup.is_none());
        let masked = dry
            .merged
            .render_for_display(false, "tt_live_secr…")
            .unwrap();
        assert!(masked.contains("tt_live_secr…"), "masked =\n{masked}");
        assert!(
            !masked.contains("tt_live_secret_codex_999"),
            "masked must hide raw key:\n{masked}"
        );
        assert!(
            masked.contains("[mcp_servers.tokentrimmer]"),
            "masked =\n{masked}"
        );

        // 2. Creating a brand-new config.toml writes valid TOML with no backup.
        let created = install_one_for_client(
            McpClient::Codex,
            &fresh_path,
            "tt",
            Some("tt_live_secret_codex_999"),
            Some("https://gw.example/v1"),
            false,
        )
        .unwrap();
        assert!(created.created);
        assert!(created.backup.is_none());
        let raw_new = std::fs::read_to_string(&fresh_path).unwrap();
        let parsed_new: toml::Table = toml::from_str(&raw_new).unwrap();
        let tt_entry = parsed_new["mcp_servers"]["tokentrimmer"]
            .as_table()
            .unwrap();
        assert_eq!(tt_entry["command"].as_str(), Some("tt"));
        assert_eq!(
            tt_entry["args"].as_array().unwrap(),
            &vec![toml::Value::String("mcp".to_string())]
        );
        assert_eq!(
            tt_entry["env"]["TT_API_KEY"].as_str(),
            Some("tt_live_secret_codex_999")
        );
        assert_eq!(
            tt_entry["env"]["TT_API_BASE"].as_str(),
            Some("https://gw.example/v1")
        );
        assert!(is_tokentrimmer_configured(McpClient::Codex, &raw_new));

        // 3. Merging into an existing config.toml preserves [model], top-level
        //    keys, and sibling [mcp_servers.*] tables, and writes a backup.
        let existing_path = dir.path().join("existing-codex.toml");
        let original = r#"approval_policy = "on-request"

[model]
name = "gpt-5.4"
reasoning_effort = "high"

[mcp_servers.other]
command = "npx"
args = ["-y", "other-mcp"]

[mcp_servers.tokentrimmer]
command = "old-tt"
args = ["stale"]
"#;
        std::fs::write(&existing_path, original).unwrap();

        let updated = install_one_for_client(
            McpClient::Codex,
            &existing_path,
            "tt",
            Some("tt_live_updated_key"),
            None,
            false,
        )
        .unwrap();
        assert!(!updated.created);
        let bak = updated.backup.expect("backup must be created");
        assert_eq!(std::fs::read_to_string(&bak).unwrap(), original);

        let merged_raw = std::fs::read_to_string(&existing_path).unwrap();
        let merged: toml::Table = toml::from_str(&merged_raw).unwrap();
        assert_eq!(merged["approval_policy"].as_str(), Some("on-request"));
        assert_eq!(merged["model"]["name"].as_str(), Some("gpt-5.4"));
        assert_eq!(merged["model"]["reasoning_effort"].as_str(), Some("high"));
        assert_eq!(
            merged["mcp_servers"]["other"]["command"].as_str(),
            Some("npx")
        );
        assert_eq!(
            merged["mcp_servers"]["tokentrimmer"]["command"].as_str(),
            Some("tt")
        );
        assert_eq!(
            merged["mcp_servers"]["tokentrimmer"]["env"]["TT_API_KEY"].as_str(),
            Some("tt_live_updated_key")
        );
        assert!(merged["mcp_servers"]["tokentrimmer"]["env"]
            .as_table()
            .unwrap()
            .get("TT_API_BASE")
            .is_none());

        // 4. Non-table `mcp_servers` and malformed TOML fail cleanly without clobbering.
        let bad_table = toml::from_str::<toml::Table>("mcp_servers = \"oops\"\n").unwrap();
        let err = merge_codex_config(
            bad_table,
            build_codex_server_entry("tt", Some("tt_live_k"), None),
        )
        .unwrap_err();
        assert!(err.to_string().contains("mcp_servers"));

        let bad_path = dir.path().join("broken.toml");
        std::fs::write(&bad_path, "[broken\n").unwrap();
        let err = install_one_for_client(
            McpClient::Codex,
            &bad_path,
            "tt",
            Some("tt_live_k"),
            None,
            false,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("not valid TOML"));
        assert_eq!(std::fs::read_to_string(&bad_path).unwrap(), "[broken\n");
    }

    #[test]
    fn vscode_json_uses_servers_key_and_stdio_type_with_backup_and_dry_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".vscode").join("mcp.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = r#"{
  "inputs": [
    { "type": "promptString", "id": "api-key", "description": "Other key" }
  ],
  "servers": {
    "filesystem": {
      "type": "stdio",
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem"]
    }
  }
}
"#;
        std::fs::write(&path, original).unwrap();

        // Dry-run does not modify the file and masks TT_API_KEY.
        let dry = install_one_for_client(
            McpClient::VsCode,
            &path,
            "tt",
            Some("tt_live_vscode_secret"),
            None,
            true,
        )
        .unwrap();
        assert!(dry.backup.is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let masked = dry
            .merged
            .render_for_display(false, "tt_live_vsc…")
            .unwrap();
        assert!(masked.contains("tt_live_vsc…"));
        assert!(!masked.contains("tt_live_vscode_secret"));

        // Real write backs up and merges under `servers.tokentrimmer` (not `mcpServers`).
        let outcome = install_one_for_client(
            McpClient::VsCode,
            &path,
            "tt",
            Some("tt_live_vscode_secret"),
            Some("https://gw.example/v1"),
            false,
        )
        .unwrap();
        assert!(!outcome.created);
        let bak = outcome.backup.expect("backup must exist");
        assert_eq!(std::fs::read_to_string(&bak).unwrap(), original);

        let written_raw = std::fs::read_to_string(&path).unwrap();
        let written: Value = serde_json::from_str(&written_raw).unwrap();
        assert!(written.get("mcpServers").is_none());
        assert_eq!(written["inputs"][0]["id"], "api-key");
        assert_eq!(written["servers"]["filesystem"]["command"], "npx");
        assert_eq!(written["servers"]["tokentrimmer"]["type"], "stdio");
        assert_eq!(written["servers"]["tokentrimmer"]["command"], "tt");
        assert_eq!(written["servers"]["tokentrimmer"]["args"], json!(["mcp"]));
        assert_eq!(
            written["servers"]["tokentrimmer"]["env"]["TT_API_KEY"],
            "tt_live_vscode_secret"
        );
        assert_eq!(
            written["servers"]["tokentrimmer"]["env"]["TT_API_BASE"],
            "https://gw.example/v1"
        );
        assert!(is_tokentrimmer_configured(McpClient::VsCode, &written_raw));
        assert!(!is_tokentrimmer_configured(McpClient::VsCode, original));
    }

    #[test]
    fn windsurf_json_merges_mcp_servers_with_backup_and_dry_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join(".codeium")
            .join("windsurf")
            .join("mcp_config.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = r#"{
  "mcpServers": {
    "github": { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-github"] }
  }
}
"#;
        std::fs::write(&path, original).unwrap();

        let dry = install_one_for_client(
            McpClient::Windsurf,
            &path,
            "tt",
            Some("tt_live_windsurf_secret"),
            None,
            true,
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let masked = dry
            .merged
            .render_for_display(false, "tt_live_win…")
            .unwrap();
        assert!(masked.contains("tt_live_win…"));
        assert!(!masked.contains("tt_live_windsurf_secret"));

        let outcome = install_one_for_client(
            McpClient::Windsurf,
            &path,
            "tt",
            Some("tt_live_windsurf_secret"),
            None,
            false,
        )
        .unwrap();
        assert!(!outcome.created);
        assert!(outcome.backup.expect("backup must be written").exists());

        let written_raw = std::fs::read_to_string(&path).unwrap();
        let written: Value = serde_json::from_str(&written_raw).unwrap();
        assert_eq!(written["mcpServers"]["github"]["command"], "npx");
        assert_eq!(written["mcpServers"]["tokentrimmer"]["command"], "tt");
        assert_eq!(
            written["mcpServers"]["tokentrimmer"]["args"],
            json!(["mcp"])
        );
        assert_eq!(
            written["mcpServers"]["tokentrimmer"]["env"]["TT_API_KEY"],
            "tt_live_windsurf_secret"
        );
        assert!(is_tokentrimmer_configured(
            McpClient::Windsurf,
            &written_raw
        ));
    }
}
