//! Zero-dependency synchronous Language Server Protocol (LSP) server for
//! `tt-inspect lsp` (and `tt inspect lsp`).
//!
//! Speaks standard JSON-RPC 2.0 `Content-Length` framing over stdio so any
//! LSP-capable editor (VS Code, Cursor, Windsurf, Neovim, Zed, Helix, Emacs)
//! gets real-time TokenTrimmer diagnostics and AST-verified Quick Fixes with
//! zero extra Cargo dependencies.
//!
//! Supported lifecycle & document features:
//! - `initialize` / `initialized` (`textDocumentSync: Full` [1],
//!   `codeActionProvider: { codeActionKinds: ["quickfix", "source.fixAll.tokentrimmer"] }`)
//! - `textDocument/didOpen`, `textDocument/didChange`, `textDocument/didSave`,
//!   `textDocument/didClose` → `textDocument/publishDiagnostics`
//! - `textDocument/codeAction` → per-finding `quickfix` (`isPreferred: true`)
//!   + aggregate `source.fixAll.tokentrimmer` using [`crate::fix::fix_source_with_options`]
//! - `shutdown` / `exit`

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tt_inspect_core::{Finding, Language, Severity};

use crate::fix::{default_engine, fix_source_with_options, FixOptions, TextEdit};

const LSP_SOURCE: &str = "tt-inspect";
const CODE_ACTION_KIND_QUICKFIX: &str = "quickfix";
const CODE_ACTION_KIND_FIX_ALL: &str = "source.fixAll.tokentrimmer";
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;

/// 0-based UTF-16 LSP position (`line`, `character`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspPosition {
    pub line: u32,
    pub character: u32,
}

/// 0-based UTF-16 LSP range (`start`..`end`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspRange {
    pub start: LspPosition,
    pub end: LspPosition,
}

#[derive(Debug, Clone)]
struct OpenDocument {
    path: PathBuf,
    language: Option<Language>,
    text: String,
    findings: Vec<Finding>,
}

/// Run the LSP server synchronously over process `stdin` / `stdout`.
pub fn run_stdio() -> anyhow::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let reader = BufReader::new(stdin.lock());
    let writer = BufWriter::new(stdout.lock());
    serve(reader, writer)
}

/// Run the LSP message loop over arbitrary `BufRead` / `Write` streams.
///
/// Exposed publicly so integration tests can drive full LSP sessions either
/// in-process or against a spawned child process.
pub fn serve<R: BufRead, W: Write>(mut reader: R, mut writer: W) -> anyhow::Result<()> {
    let mut server = LspServer::new();
    while let Some(msg) = read_message(&mut reader)? {
        let should_exit = server.handle_message(&msg, &mut writer)?;
        if should_exit {
            break;
        }
    }
    Ok(())
}

/// Read one `Content-Length`-framed JSON-RPC 2.0 message from `reader`.
///
/// Returns `Ok(None)` cleanly on EOF before any header bytes are read.
pub fn read_message<R: BufRead>(reader: &mut R) -> anyhow::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut saw_any_header = false;
    let mut header_line = String::new();

    loop {
        header_line.clear();
        let bytes_read = reader.read_line(&mut header_line)?;
        if bytes_read == 0 {
            if !saw_any_header {
                return Ok(None);
            }
            anyhow::bail!("unexpected EOF while reading LSP headers");
        }

        let trimmed = header_line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if saw_any_header {
                break;
            }
            // Tolerate stray blank lines between frames.
            continue;
        }

        saw_any_header = true;
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                let len: usize = value.trim().parse().map_err(|e| {
                    anyhow::anyhow!("invalid Content-Length header {:?}: {e}", value.trim())
                })?;
                content_length = Some(len);
            }
        }
    }

    let length = content_length
        .ok_or_else(|| anyhow::anyhow!("missing Content-Length header in LSP message"))?;
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;

    let parsed: Value = serde_json::from_slice(&body)
        .map_err(|e| anyhow::anyhow!("invalid JSON-RPC payload: {e}"))?;
    Ok(Some(parsed))
}

/// Write one `Content-Length`-framed JSON-RPC 2.0 message to `writer` and flush.
pub fn write_message<W: Write>(writer: &mut W, msg: &Value) -> anyhow::Result<()> {
    let payload = serde_json::to_vec(msg)?;
    write!(writer, "Content-Length: {}\r\n\r\n", payload.len())?;
    writer.write_all(&payload)?;
    writer.flush()?;
    Ok(())
}

/// Convert a UTF-8 byte offset in `source` into a 0-based UTF-16 [`LspPosition`].
///
/// Out-of-bounds offsets are clamped to `source.len()`, and mid-codepoint byte
/// offsets are snapped down to the nearest UTF-8 character boundary.
#[must_use]
pub fn byte_offset_to_lsp_pos(source: &str, byte_offset: usize) -> LspPosition {
    let mut clamped = byte_offset.min(source.len());
    while clamped > 0 && !source.is_char_boundary(clamped) {
        clamped -= 1;
    }

    let mut line: u32 = 0;
    let mut character: u32 = 0;
    for ch in source[..clamped].chars() {
        if ch == '\n' {
            line = line.saturating_add(1);
            character = 0;
        } else {
            character = character.saturating_add(ch.len_utf16() as u32);
        }
    }
    LspPosition { line, character }
}

/// Convert a 0-based UTF-16 [`LspPosition`] back into a UTF-8 byte offset in `source`.
#[must_use]
pub fn lsp_pos_to_byte_offset(source: &str, pos: LspPosition) -> usize {
    let mut cur_line: u32 = 0;
    let mut line_start: usize = 0;

    for (idx, ch) in source.char_indices() {
        if cur_line == pos.line {
            line_start = idx;
            break;
        }
        if ch == '\n' {
            cur_line = cur_line.saturating_add(1);
            line_start = idx + ch.len_utf8();
        }
    }

    if cur_line < pos.line {
        return source.len();
    }

    let mut utf16_col: u32 = 0;
    let rest = &source[line_start..];
    for (rel_idx, ch) in rest.char_indices() {
        if ch == '\n' || utf16_col >= pos.character {
            return line_start + rel_idx;
        }
        utf16_col = utf16_col.saturating_add(ch.len_utf16() as u32);
    }
    source.len()
}

/// Compute a 0-based UTF-16 [`LspRange`] highlighting the non-indentation span
/// of 1-based `line_1based` in `source`.
#[must_use]
pub fn line_range_utf16(source: &str, line_1based: u32) -> LspRange {
    let target_line = line_1based.saturating_sub(1);
    let Some(raw_line) = source.split('\n').nth(target_line as usize) else {
        return LspRange {
            start: LspPosition {
                line: target_line,
                character: 0,
            },
            end: LspPosition {
                line: target_line,
                character: 0,
            },
        };
    };

    let line_text = raw_line.strip_suffix('\r').unwrap_or(raw_line);
    let end_char: u32 = line_text.chars().map(|c| c.len_utf16() as u32).sum();
    let indent_char: u32 = line_text
        .chars()
        .take_while(|c| c.is_whitespace())
        .map(|c| c.len_utf16() as u32)
        .sum();
    let start_char = if indent_char < end_char {
        indent_char
    } else {
        0
    };

    LspRange {
        start: LspPosition {
            line: target_line,
            character: start_char,
        },
        end: LspPosition {
            line: target_line,
            character: end_char,
        },
    }
}

/// Decode a `file://` URI into a filesystem [`PathBuf`]. Non-`file://` URIs
/// (such as `untitled:` buffers) are preserved verbatim as a virtual path.
#[must_use]
pub fn uri_to_path(uri: &str) -> PathBuf {
    let Some(rest) = uri.strip_prefix("file://") else {
        return PathBuf::from(uri);
    };
    let raw_path = if let Some(after_local) = rest.strip_prefix("localhost/") {
        format!("/{after_local}")
    } else {
        rest.to_string()
    };

    let decoded = percent_decode(&raw_path);
    // Strip leading slash on Windows drive-letter URIs like `/C:/repo/app.py`.
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        PathBuf::from(&decoded[1..])
    } else {
        PathBuf::from(decoded)
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Detect the TokenTrimmer [`Language`] for an LSP document URI (and optional
/// `languageId` from `didOpen`).
///
/// Recognizes `.py`, `.ts`, `.tsx`, `.js`, `.jsx`, `.mjs`, `.cjs`, `.md`,
/// `.toml`, `.yaml`, `.yml`, `.json`, and `.cursorrules`.
#[must_use]
pub fn detect_language_from_uri(uri: &str, language_id: Option<&str>) -> Option<Language> {
    let path = uri_to_path(uri);
    if let Some(lang) = detect_language_from_path(&path) {
        return Some(lang);
    }
    language_id.and_then(detect_language_from_id)
}

fn detect_language_from_path(path: &Path) -> Option<Language> {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if let Some(lang) = Language::from_extension(&lower) {
            return Some(lang);
        }
        if matches!(lower.as_str(), "toml" | "yaml" | "yml" | "json") {
            return Some(Language::Markdown);
        }
    }
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(".cursorrules"))
    {
        return Some(Language::Markdown);
    }
    None
}

fn detect_language_from_id(language_id: &str) -> Option<Language> {
    match language_id.trim().to_ascii_lowercase().as_str() {
        "python" => Some(Language::Python),
        "typescript" | "typescriptreact" => Some(Language::Typescript),
        "javascript" | "javascriptreact" => Some(Language::Javascript),
        "markdown" | "toml" | "yaml" | "json" | "jsonc" => Some(Language::Markdown),
        _ => None,
    }
}

fn lsp_severity(sev: Severity) -> u8 {
    match sev {
        Severity::Critical | Severity::High => 1, // DiagnosticSeverity.Error
        Severity::Medium => 2,                    // DiagnosticSeverity.Warning
        Severity::Low => 3,                       // DiagnosticSeverity.Information
    }
}

fn diagnostic_to_json(source: &str, finding: &Finding) -> Value {
    let range = line_range_utf16(source, finding.line);
    let message = match finding.fix_hint.as_deref().map(str::trim) {
        Some(hint) if !hint.is_empty() => format!("{} (Hint: {hint})", finding.message),
        _ => finding.message.clone(),
    };
    json!({
        "range": range,
        "severity": lsp_severity(finding.severity),
        "code": finding.rule_id,
        "source": LSP_SOURCE,
        "message": message,
    })
}

fn text_edits_to_lsp(source: &str, edits: &[TextEdit]) -> Vec<Value> {
    edits
        .iter()
        .map(|edit| {
            let start = byte_offset_to_lsp_pos(source, edit.start);
            let end = byte_offset_to_lsp_pos(source, edit.end);
            json!({
                "range": LspRange { start, end },
                "newText": edit.replacement,
            })
        })
        .collect()
}

fn apply_incremental_change(text: &mut String, range: LspRange, new_text: &str) {
    let start = lsp_pos_to_byte_offset(text, range.start);
    let end = lsp_pos_to_byte_offset(text, range.end).max(start);
    if text.is_char_boundary(start) && text.is_char_boundary(end) {
        text.replace_range(start..end, new_text);
    }
}

fn code_action_kind_matches(only: &[String], candidate: &str) -> bool {
    if only.is_empty() {
        return true;
    }
    only.iter().any(|requested| {
        candidate == requested
            || candidate
                .strip_prefix(requested.as_str())
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

struct LspServer {
    documents: HashMap<String, OpenDocument>,
    shutdown_requested: bool,
}

impl LspServer {
    fn new() -> Self {
        Self {
            documents: HashMap::new(),
            shutdown_requested: false,
        }
    }

    fn handle_message<W: Write>(&mut self, msg: &Value, writer: &mut W) -> anyhow::Result<bool> {
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let id = msg.get("id");
        let params = msg.get("params");

        match method {
            "initialize" => {
                if let Some(req_id) = id {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "capabilities": {
                                "textDocumentSync": 1,
                                "codeActionProvider": {
                                    "codeActionKinds": [
                                        CODE_ACTION_KIND_QUICKFIX,
                                        CODE_ACTION_KIND_FIX_ALL
                                    ]
                                }
                            },
                            "serverInfo": {
                                "name": LSP_SOURCE,
                                "version": env!("CARGO_PKG_VERSION"),
                            }
                        }
                    });
                    write_message(writer, &resp)?;
                }
            }
            "initialized" => {}
            "shutdown" => {
                self.shutdown_requested = true;
                if let Some(req_id) = id {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": Value::Null,
                    });
                    write_message(writer, &resp)?;
                }
            }
            "exit" => {
                return Ok(true);
            }
            "textDocument/didOpen" => {
                if let Some(p) = params {
                    self.handle_did_open(p, writer)?;
                }
            }
            "textDocument/didChange" => {
                if let Some(p) = params {
                    self.handle_did_change(p, writer)?;
                }
            }
            "textDocument/didSave" => {
                if let Some(p) = params {
                    self.handle_did_save(p, writer)?;
                }
            }
            "textDocument/didClose" => {
                if let Some(p) = params {
                    self.handle_did_close(p, writer)?;
                }
            }
            "textDocument/codeAction" => {
                if let Some(req_id) = id {
                    let actions = params
                        .map(|p| self.compute_code_actions(p))
                        .unwrap_or_default();
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": actions,
                    });
                    write_message(writer, &resp)?;
                }
            }
            _ => {
                // Unknown request (has id) -> return standard JSON-RPC MethodNotFound
                // so the client never blocks waiting for a response.
                if let Some(req_id) = id {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {
                            "code": JSONRPC_METHOD_NOT_FOUND,
                            "message": format!("Method not found: {method}"),
                        }
                    });
                    write_message(writer, &resp)?;
                }
            }
        }

        let _ = self.shutdown_requested;
        Ok(false)
    }

    fn handle_did_open<W: Write>(&mut self, params: &Value, writer: &mut W) -> anyhow::Result<()> {
        let Some(td) = params.get("textDocument") else {
            return Ok(());
        };
        let Some(uri) = td.get("uri").and_then(Value::as_str) else {
            return Ok(());
        };
        let text = td
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let language_id = td.get("languageId").and_then(Value::as_str);
        let path = uri_to_path(uri);
        let language = detect_language_from_uri(uri, language_id);

        let findings = scan_in_memory(&text, language, &path);
        let diagnostics: Vec<Value> = findings
            .iter()
            .map(|f| diagnostic_to_json(&text, f))
            .collect();

        self.documents.insert(
            uri.to_string(),
            OpenDocument {
                path,
                language,
                text,
                findings,
            },
        );

        publish_diagnostics(writer, uri, diagnostics)
    }

    fn handle_did_change<W: Write>(
        &mut self,
        params: &Value,
        writer: &mut W,
    ) -> anyhow::Result<()> {
        let Some(uri) = params
            .get("textDocument")
            .and_then(|td| td.get("uri"))
            .and_then(Value::as_str)
        else {
            return Ok(());
        };
        let Some(changes) = params.get("contentChanges").and_then(Value::as_array) else {
            return Ok(());
        };

        let doc = self
            .documents
            .entry(uri.to_string())
            .or_insert_with(|| OpenDocument {
                path: uri_to_path(uri),
                language: detect_language_from_uri(uri, None),
                text: String::new(),
                findings: Vec::new(),
            });

        for change in changes {
            let Some(new_text) = change.get("text").and_then(Value::as_str) else {
                continue;
            };
            if let Some(range_val) = change.get("range") {
                if let Ok(range) = serde_json::from_value::<LspRange>(range_val.clone()) {
                    apply_incremental_change(&mut doc.text, range, new_text);
                    continue;
                }
            }
            doc.text = new_text.to_string();
        }

        doc.findings = scan_in_memory(&doc.text, doc.language, &doc.path);
        let diagnostics: Vec<Value> = doc
            .findings
            .iter()
            .map(|f| diagnostic_to_json(&doc.text, f))
            .collect();

        publish_diagnostics(writer, uri, diagnostics)
    }

    fn handle_did_save<W: Write>(&mut self, params: &Value, writer: &mut W) -> anyhow::Result<()> {
        let Some(uri) = params
            .get("textDocument")
            .and_then(|td| td.get("uri"))
            .and_then(Value::as_str)
        else {
            return Ok(());
        };

        if let Some(saved_text) = params.get("text").and_then(Value::as_str) {
            let doc = self
                .documents
                .entry(uri.to_string())
                .or_insert_with(|| OpenDocument {
                    path: uri_to_path(uri),
                    language: detect_language_from_uri(uri, None),
                    text: String::new(),
                    findings: Vec::new(),
                });
            doc.text = saved_text.to_string();
        }

        let Some(doc) = self.documents.get_mut(uri) else {
            return Ok(());
        };

        doc.findings = scan_in_memory(&doc.text, doc.language, &doc.path);
        let diagnostics: Vec<Value> = doc
            .findings
            .iter()
            .map(|f| diagnostic_to_json(&doc.text, f))
            .collect();

        publish_diagnostics(writer, uri, diagnostics)
    }

    fn handle_did_close<W: Write>(&mut self, params: &Value, writer: &mut W) -> anyhow::Result<()> {
        let Some(uri) = params
            .get("textDocument")
            .and_then(|td| td.get("uri"))
            .and_then(Value::as_str)
        else {
            return Ok(());
        };

        self.documents.remove(uri);
        publish_diagnostics(writer, uri, Vec::new())
    }

    fn compute_code_actions(&self, params: &Value) -> Vec<Value> {
        let Some(uri) = params
            .get("textDocument")
            .and_then(|td| td.get("uri"))
            .and_then(Value::as_str)
        else {
            return Vec::new();
        };
        let Some(doc) = self.documents.get(uri) else {
            return Vec::new();
        };
        let Some(language) = doc.language else {
            return Vec::new();
        };
        if doc.findings.is_empty() {
            return Vec::new();
        }

        let requested_range: Option<LspRange> = params
            .get("range")
            .and_then(|r| serde_json::from_value(r.clone()).ok());
        let only_kinds: Vec<String> = params
            .get("context")
            .and_then(|c| c.get("only"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();

        let want_quickfix = code_action_kind_matches(&only_kinds, CODE_ACTION_KIND_QUICKFIX);
        let want_fix_all = code_action_kind_matches(&only_kinds, CODE_ACTION_KIND_FIX_ALL);
        let path_str = doc.path.to_string_lossy();
        let fix_opts = FixOptions::default();

        let mut actions = Vec::new();

        if want_quickfix {
            for finding in &doc.findings {
                let finding_line = finding.line.saturating_sub(1);
                if let Some(range) = requested_range {
                    if finding_line < range.start.line || finding_line > range.end.line {
                        continue;
                    }
                }

                let outcome = fix_source_with_options(
                    &doc.text,
                    language,
                    &path_str,
                    std::slice::from_ref(finding),
                    fix_opts,
                );
                if outcome.applied_edits.is_empty() {
                    continue;
                }

                let summary = outcome.applied_edits[0].description.clone();
                let lsp_edits = text_edits_to_lsp(&doc.text, &outcome.applied_edits);
                let diag = diagnostic_to_json(&doc.text, finding);
                actions.push(json!({
                    "title": format!("TokenTrimmer: {summary} ({})", finding.rule_id),
                    "kind": CODE_ACTION_KIND_QUICKFIX,
                    "isPreferred": true,
                    "diagnostics": [diag],
                    "edit": {
                        "changes": {
                            uri: lsp_edits
                        }
                    }
                }));
            }
        }

        if want_fix_all {
            let all_outcome =
                fix_source_with_options(&doc.text, language, &path_str, &doc.findings, fix_opts);
            if !all_outcome.applied_edits.is_empty() {
                let edit_count = all_outcome.applied_edits.len();
                let lsp_edits = text_edits_to_lsp(&doc.text, &all_outcome.applied_edits);
                let noun = if edit_count == 1 { "edit" } else { "edits" };
                actions.push(json!({
                    "title": format!("TokenTrimmer: Fix all auto-fixable issues ({edit_count} {noun})"),
                    "kind": CODE_ACTION_KIND_FIX_ALL,
                    "edit": {
                        "changes": {
                            uri: lsp_edits
                        }
                    }
                }));
            }
        }

        actions
    }
}

fn scan_in_memory(source: &str, language: Option<Language>, path: &Path) -> Vec<Finding> {
    let Some(lang) = language else {
        return Vec::new();
    };
    let engine = default_engine();
    engine.scan_source(source, lang, path)
}

fn publish_diagnostics<W: Write>(
    writer: &mut W,
    uri: &str,
    diagnostics: Vec<Value>,
) -> anyhow::Result<()> {
    let notif = json!({
        "jsonrpc": "2.0",
        "method": "textDocument/publishDiagnostics",
        "params": {
            "uri": uri,
            "diagnostics": diagnostics,
        }
    });
    write_message(writer, &notif)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_offset_to_lsp_pos_handles_ascii_bmp_and_surrogate_pairs() {
        // 'é' = 2 UTF-8 bytes, 1 UTF-16 code unit.
        // '🚀' = 4 UTF-8 bytes, 2 UTF-16 code units (surrogate pair).
        let src = "café 🚀\nmodel=\"gpt-4\"\n";

        assert_eq!(
            byte_offset_to_lsp_pos(src, 0),
            LspPosition {
                line: 0,
                character: 0
            }
        );
        // After "café " = 3 + 2 + 1 = 6 UTF-8 bytes -> 5 UTF-16 code units.
        let rocket_start = src.find('🚀').unwrap();
        assert_eq!(rocket_start, 6);
        assert_eq!(
            byte_offset_to_lsp_pos(src, rocket_start),
            LspPosition {
                line: 0,
                character: 5
            }
        );
        // Right after '🚀' = 6 + 4 = 10 UTF-8 bytes -> 5 + 2 = 7 UTF-16 code units.
        let after_rocket = rocket_start + '🚀'.len_utf8();
        assert_eq!(
            byte_offset_to_lsp_pos(src, after_rocket),
            LspPosition {
                line: 0,
                character: 7
            }
        );
        // Start of line 1 ("model=...").
        let line1_start = src.find("model").unwrap();
        assert_eq!(
            byte_offset_to_lsp_pos(src, line1_start),
            LspPosition {
                line: 1,
                character: 0
            }
        );
        // Round-trip back to byte offset.
        assert_eq!(
            lsp_pos_to_byte_offset(
                src,
                LspPosition {
                    line: 0,
                    character: 7
                }
            ),
            after_rocket
        );
    }

    #[test]
    fn uri_decoding_and_language_detection_cover_all_supported_extensions() {
        assert_eq!(
            uri_to_path("file:///Users/dev/my%20repo/app.py"),
            PathBuf::from("/Users/dev/my repo/app.py")
        );
        assert_eq!(
            uri_to_path("file:///C:/repo/app.ts"),
            PathBuf::from("C:/repo/app.ts")
        );

        assert_eq!(
            detect_language_from_uri("file:///a.py", None),
            Some(Language::Python)
        );
        assert_eq!(
            detect_language_from_uri("file:///a.ts", None),
            Some(Language::Typescript)
        );
        assert_eq!(
            detect_language_from_uri("file:///a.tsx", None),
            Some(Language::Typescript)
        );
        for ext in ["js", "jsx", "mjs", "cjs"] {
            assert_eq!(
                detect_language_from_uri(&format!("file:///a.{ext}"), None),
                Some(Language::Javascript)
            );
        }
        for ext in ["md", "toml", "yaml", "yml", "json"] {
            assert_eq!(
                detect_language_from_uri(&format!("file:///a.{ext}"), None),
                Some(Language::Markdown)
            );
        }
        assert_eq!(detect_language_from_uri("file:///a.rs", None), None);
    }
}
