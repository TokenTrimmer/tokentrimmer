//! Formatting helpers that turn a slice of [`Finding`]s into a human-readable
//! markdown report, a machine-readable JSON array, a SARIF 2.1.0 log, a
//! self-contained HTML audit report, a Shields.io endpoint JSON badge, an
//! inline SVG status badge, GitHub Actions workflow commands (`github`/`gha`),
//! or grep/editor-friendly single-line compact diagnostics (`compact`).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::Serialize;
use serde_json::{json, Value};

use crate::{Finding, Severity};

/// SARIF schema URL that the 2.1.0 spec recommends for the `$schema` field.
const SARIF_SCHEMA: &str =
    "https://raw.githubusercontent.com/oasis-tcs/sarif-spec/main/sarif-2.1/schema/sarif-schema-2.1.0.json";

/// Canonical list of rule IDs with default deterministic AST-verified autofix
/// support in `tt-inspect --fix`.
///
/// Shared as the single source of truth with `tt-inspect-cli`'s autofix engine
/// so JSON/SARIF/HTML metadata and `--fix` behavior never drift.
pub const AUTOFIXABLE_RULE_IDS: &[&str] = &[
    "cache-openai-prompt-cache-key-missing",
    "cache-non-deterministic-tools",
    "cache-anthropic-breakpoint-overflow",
    "output-n-greater-than-one",
    "cache-anthropic-ttl-order-invalid",
    "cache-anthropic-tools-not-cached",
    "cache-anthropic-prompt-cache-missing",
    "openai-responses-store-default-true",
    "model-reasoning-effort-default-high",
    "model-deprecated",
    "lib-anthropic-sdk-no-cache-control",
    "prompt-volatile-in-system-prompt",
    "openai-stream-missing-include-usage",
    "model-thinking-budget-excessive",
    "cache-openai-prompt-cache-retention-eligible",
    "openai-reasoning-deprecated-max-tokens",
    "vercel-ai-unbounded-tool-steps",
    "vercel-ai-anthropic-cache-missing",
    "langgraph-recursion-limit-unbounded",
    "gemini-cached-content-excessive-ttl",
    "openai-responses-unbounded-tool-calls",
    "openai-web-search-high-context-size",
    "anthropic-effort-max-or-high",
    "cache-openai-volatile-prompt-cache-key",
    "prompt-dynamic-prefix-breaks-cache",
];

/// Returns `true` when `rule_id` has a default deterministic autofixer in
/// `tt-inspect --fix`.
#[must_use]
pub fn is_rule_autofixable(rule_id: &str) -> bool {
    AUTOFIXABLE_RULE_IDS.contains(&rule_id)
}

/// A single SARIF 2.1.0 text replacement inside an artifact change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SarifReplacement {
    /// 1-based inclusive start line in the original file.
    pub start_line: u32,
    /// 1-based inclusive start UTF-8 character column in the original file.
    pub start_column: u32,
    /// 1-based inclusive end line in the original file.
    pub end_line: u32,
    /// 1-based exclusive end UTF-8 character column in the original file.
    pub end_column: u32,
    /// 0-based UTF-8 character offset from start of file.
    pub char_offset: usize,
    /// Number of UTF-8 characters deleted starting at `char_offset`.
    pub char_length: usize,
    /// UTF-8 text inserted in place of the deleted region.
    pub inserted_text: String,
}

/// A SARIF 2.1.0 `artifactChange` carrying deterministic replacements for one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SarifArtifactChange {
    pub artifact_uri: String,
    pub replacements: Vec<SarifReplacement>,
}

/// A SARIF 2.1.0 `fix` object bound to a specific finding index in `findings`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SarifResultFix {
    /// Index into the `findings` slice passed to [`format_sarif_with_fixes`].
    pub finding_index: usize,
    /// Human-readable description of the fix (`fix.description.text`).
    pub description: String,
    /// One or more artifact changes implementing the fix.
    pub artifact_changes: Vec<SarifArtifactChange>,
}

/// Map an Inspect [`Severity`] to a SARIF result/configuration `level`.
///
/// SARIF only defines `error`, `warning`, `note`, and `none`. We collapse the
/// four Inspect severities onto the three meaningful SARIF levels so that
/// GitHub Code Scanning renders the annotations with sensible weight:
/// `Critical`/`High` → `error`, `Medium` → `warning`, `Low` → `note`.
fn sarif_level(sev: Severity) -> &'static str {
    match sev {
        Severity::Critical | Severity::High => "error",
        Severity::Medium => "warning",
        Severity::Low => "note",
    }
}

#[derive(Serialize)]
struct JsonFinding<'a> {
    #[serde(flatten)]
    finding: &'a Finding,
    autofixable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix_command: Option<String>,
}

fn fix_command_for_finding(finding: &Finding) -> String {
    let target = finding.file.trim();
    if target.is_empty() {
        "tt-inspect . --fix".to_string()
    } else if target.chars().any(char::is_whitespace) {
        format!("tt-inspect \"{}\" --fix", target.replace('"', "\\\""))
    } else {
        format!("tt-inspect {target} --fix")
    }
}

/// Render `findings` as a pretty-printed JSON array.
///
/// Each element preserves every [`Finding`] field at top level and adds
/// `autofixable: bool` (plus `fix_command` when autofixable).
///
/// Returns `"[]"` on serialisation failure (which should never occur given
/// the types involved).
pub fn format_json(findings: &[Finding]) -> String {
    let enriched: Vec<JsonFinding<'_>> = findings
        .iter()
        .map(|finding| {
            let autofixable = is_rule_autofixable(&finding.rule_id);
            JsonFinding {
                finding,
                autofixable,
                fix_command: autofixable.then(|| fix_command_for_finding(finding)),
            }
        })
        .collect();
    serde_json::to_string_pretty(&enriched).unwrap_or_else(|_| "[]".into())
}

/// Maximum number of findings rendered in a Markdown summary table before
/// truncating with `...and N more findings`.
const MAX_MARKDOWN_FINDINGS: usize = 25;

fn severity_badge(sev: Severity) -> &'static str {
    match sev {
        Severity::Critical => "🔴 Critical",
        Severity::High => "🟠 High",
        Severity::Medium => "🟡 Medium",
        Severity::Low => "🔵 Low",
    }
}

/// `text` as one code span in a Markdown table cell. Nothing in a code span is
/// markup, so a backtick is the only character that could end it early.
#[must_use]
pub fn markdown_code_cell(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("`{}`", line.replace('`', "'").replace('|', "\\|"))
}

/// Make text safe for one cell of a Markdown table: one line, no stray pipes,
/// and no markup outside code spans. Findings quote the scanned source, so
/// without this a pull request could place links or HTML in its own report.
#[must_use]
pub fn escape_markdown_cell(text: &str) -> String {
    let mut line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    while line.contains("``") {
        line = line.replace("``", "`");
    }
    let pieces: Vec<&str> = line.split('`').collect();
    let last = pieces.len() - 1;
    let mut out = String::with_capacity(line.len());
    for (i, piece) in pieces.iter().enumerate() {
        let in_code = i % 2 == 1 && i < last;
        if i > 0 {
            // A backtick that nothing closes is an ordinary character.
            out.push_str(if i == last && i % 2 == 1 { "\\`" } else { "`" });
        }
        if in_code {
            out.push_str(piece);
        } else {
            let text = piece.replace('\\', "\\\\").replace('<', "&lt;");
            // GitHub turns bare addresses and @names into links. An invisible
            // space stops that and leaves the text readable.
            let text = text
                .replace("://", ":\u{200b}//")
                .replace("www.", "www\u{200b}.")
                .replace('@', "@\u{200b}");
            out.push_str(&text.replace('[', "\\["));
        }
    }
    out.replace('|', "\\|")
}

/// Render `findings` as a crisp Markdown findings summary table ordered by
/// severity (descending).
///
/// - When `findings` is empty, emits `"No static-analysis issues found.\n"`.
/// - When `findings` has more than 25 entries, shows the top 25 ordered by
///   severity and appends `...and N more findings`.
pub fn format_markdown(findings: &[Finding]) -> String {
    if findings.is_empty() {
        return "No static-analysis issues found.\n".into();
    }

    let mut ordered: Vec<&Finding> = findings.iter().collect();
    ordered.sort_by(|a, b| {
        b.severity
            .weight()
            .cmp(&a.severity.weight())
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.rule_id.cmp(&b.rule_id))
    });

    let count = |s: Severity| ordered.iter().filter(|f| f.severity == s).count();
    let (c, h, m, l) = (
        count(Severity::Critical),
        count(Severity::High),
        count(Severity::Medium),
        count(Severity::Low),
    );

    let mut out = String::new();
    out.push_str(&format!(
        "**{}** finding(s) ({c} critical · {h} high · {m} medium · {l} low)\n\n",
        ordered.len()
    ));
    out.push_str("| Severity | Rule | Location | Message |\n");
    out.push_str("|---|---|---|---|\n");

    for f in ordered.iter().take(MAX_MARKDOWN_FINDINGS) {
        let sev = severity_badge(f.severity);
        let rule = markdown_code_cell(&f.rule_id);
        let loc = markdown_code_cell(&format!("{}:{}", f.file, f.line));
        let msg = escape_markdown_cell(&f.message);
        let details = match &f.fix_hint {
            Some(hint) if !hint.trim().is_empty() => {
                format!("{msg}<br>_Fix: {}_", escape_markdown_cell(hint))
            }
            _ => msg,
        };
        out.push_str(&format!("| {sev} | {rule} | {loc} | {details} |\n"));
    }

    if ordered.len() > MAX_MARKDOWN_FINDINGS {
        let remaining = ordered.len() - MAX_MARKDOWN_FINDINGS;
        out.push_str(&format!("\n...and {remaining} more findings\n"));
    }

    out
}

/// Render `findings` as a **SARIF 2.1.0** log (Static Analysis Results
/// Interchange Format), suitable for upload to the GitHub Code Scanning /
/// Security tab and for inline PR annotations.
///
/// The shape produced is the minimal-but-complete required set:
///
/// ```text
/// {
///   "$schema": "...sarif-schema-2.1.0.json",
///   "version": "2.1.0",
///   "runs": [{
///     "tool": { "driver": { "name": "TokenTrimmer Inspect", ..., "rules": [ ... ] } },
///     "results": [{
///       "ruleId": "<rule_id>",
///       "level": "error" | "warning" | "note",
///       "message": { "text": "<message>" },
///       "locations": [{ "physicalLocation": {
///         "artifactLocation": { "uri": "<repo-relative path>" },
///         "region": { "startLine": <line> }
///       }}],
///       "properties": { "confidence": <0..1>, "fixHint"?: "...", "estMonthlyUsd"?: <n> }
///     }]
///   }]
/// }
/// ```
///
/// The `tool.driver.rules[]` array is derived from the distinct `rule_id`s
/// present in `findings`, each carrying a `defaultConfiguration.level` mapped
/// from the finding's severity. A clean scan therefore produces a valid SARIF
/// log with an empty `rules[]` and empty `results[]`.
///
/// Dependency-light by design: this is hand-built `serde_json` — no SARIF
/// crate. Extras that don't fit the SARIF result schema (the finding's
/// `confidence`, `fix_hint`, and any future `est_monthly_usd`) are carried in
/// `result.properties` so no information is lost.
///
/// Returns `"{}"` on serialisation failure (which should never occur given the
/// types involved).
pub fn format_sarif(findings: &[Finding]) -> String {
    format_sarif_with_fixes(findings, &[])
}

/// Render `findings` as a **SARIF 2.1.0** log, attaching any deterministic
/// `result.fixes` entries (standard SARIF `artifactChanges` + `replacements`)
/// produced by `--fix-dry-run --format sarif`.
pub fn format_sarif_with_fixes(findings: &[Finding], result_fixes: &[SarifResultFix]) -> String {
    // Derive the rule descriptors from the findings. A BTreeMap keeps the
    // `rules[]` array deterministic (sorted by ruleId) regardless of finding
    // order, and de-duplicates rules that fire more than once. We keep the
    // *highest* severity seen for a given rule so the rule's default level
    // reflects its worst observed impact.
    let mut rule_levels: BTreeMap<&str, Severity> = BTreeMap::new();
    for f in findings {
        rule_levels
            .entry(f.rule_id.as_str())
            .and_modify(|existing| {
                if f.severity.weight() > existing.weight() {
                    *existing = f.severity;
                }
            })
            .or_insert(f.severity);
    }

    let rules: Vec<Value> = rule_levels
        .iter()
        .map(|(id, sev)| {
            json!({
                "id": id,
                "defaultConfiguration": { "level": sarif_level(*sev) }
            })
        })
        .collect();

    let mut fixes_by_idx: BTreeMap<usize, Vec<&SarifResultFix>> = BTreeMap::new();
    for fix in result_fixes {
        if fix.finding_index < findings.len() && !fix.artifact_changes.is_empty() {
            fixes_by_idx.entry(fix.finding_index).or_default().push(fix);
        }
    }

    let results: Vec<Value> = findings
        .iter()
        .enumerate()
        .map(|(idx, f)| {
            // SARIF physicalLocation.region.startLine must be >= 1.
            let start_line = f.line.max(1);
            let attached_fixes = fixes_by_idx.get(&idx);
            let autofixable = is_rule_autofixable(&f.rule_id) || attached_fixes.is_some();

            let mut properties = serde_json::Map::new();
            properties.insert("confidence".into(), json!(f.confidence));
            properties.insert("autofixable".into(), json!(autofixable));
            if let Some(hint) = &f.fix_hint {
                properties.insert("fixHint".into(), json!(hint));
            }

            let mut result_obj = serde_json::Map::new();
            result_obj.insert("ruleId".into(), json!(f.rule_id));
            result_obj.insert("level".into(), json!(sarif_level(f.severity)));
            result_obj.insert("message".into(), json!({ "text": f.message }));
            result_obj.insert(
                "locations".into(),
                json!([{
                    "physicalLocation": {
                        "artifactLocation": { "uri": f.file },
                        "region": { "startLine": start_line }
                    }
                }]),
            );
            if let Some(fix_list) = attached_fixes {
                let sarif_fixes: Vec<Value> = fix_list
                    .iter()
                    .map(|fix| {
                        let changes: Vec<Value> = fix
                            .artifact_changes
                            .iter()
                            .map(|change| {
                                let replacements: Vec<Value> = change
                                    .replacements
                                    .iter()
                                    .map(|r| {
                                        json!({
                                            "deletedRegion": {
                                                "startLine": r.start_line.max(1),
                                                "startColumn": r.start_column.max(1),
                                                "endLine": r.end_line.max(1),
                                                "endColumn": r.end_column.max(1),
                                                "charOffset": r.char_offset,
                                                "charLength": r.char_length
                                            },
                                            "insertedContent": {
                                                "text": r.inserted_text
                                            }
                                        })
                                    })
                                    .collect();
                                json!({
                                    "artifactLocation": { "uri": change.artifact_uri },
                                    "replacements": replacements
                                })
                            })
                            .collect();
                        json!({
                            "description": { "text": fix.description },
                            "artifactChanges": changes
                        })
                    })
                    .collect();
                result_obj.insert("fixes".into(), Value::Array(sarif_fixes));
            }
            result_obj.insert("properties".into(), Value::Object(properties));
            Value::Object(result_obj)
        })
        .collect();

    let sarif = json!({
        "$schema": SARIF_SCHEMA,
        "version": "2.1.0",
        "runs": [{
            "tool": {
                "driver": {
                    "name": "TokenTrimmer Inspect",
                    "informationUri": "https://github.com/tokentrimmer/tokentrimmer",
                    "version": env!("CARGO_PKG_VERSION"),
                    "rules": rules
                }
            },
            "results": results
        }]
    });

    serde_json::to_string_pretty(&sarif).unwrap_or_else(|_| "{}".into())
}

/// Escape text for safe inclusion in HTML / XML text nodes and quoted attributes.
fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

fn severity_counts(findings: &[Finding]) -> (usize, usize, usize, usize) {
    let count = |s: Severity| findings.iter().filter(|f| f.severity == s).count();
    (
        count(Severity::Critical),
        count(Severity::High),
        count(Severity::Medium),
        count(Severity::Low),
    )
}

fn severity_label(sev: Severity) -> &'static str {
    match sev {
        Severity::Critical => "critical",
        Severity::High => "high",
        Severity::Medium => "medium",
        Severity::Low => "low",
    }
}

/// Render `findings` as a **Shields.io Endpoint Schema** JSON badge payload:
///
/// ```json
/// {
///   "schemaVersion": 1,
///   "label": "tt-inspect",
///   "message": "passing",
///   "color": "brightgreen"
/// }
/// ```
#[must_use]
pub fn format_badge(findings: &[Finding]) -> String {
    let (c, h, m, l) = severity_counts(findings);
    let (message, color) = if findings.is_empty() {
        ("passing".to_string(), "brightgreen")
    } else {
        let mut parts = Vec::with_capacity(4);
        if c > 0 {
            parts.push(format!("{c} critical"));
        }
        if h > 0 {
            parts.push(format!("{h} high"));
        }
        if m > 0 {
            parts.push(format!("{m} medium"));
        }
        if l > 0 {
            parts.push(format!("{l} low"));
        }
        let color = if c > 0 || h > 0 { "red" } else { "yellow" };
        (parts.join(", "), color)
    };

    let payload = json!({
        "schemaVersion": 1,
        "label": "tt-inspect",
        "message": message,
        "color": color
    });
    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into())
}

/// Render `findings` as a self-contained inline SVG status badge suitable for
/// direct README or build-artifact embedding.
#[must_use]
pub fn format_svg(findings: &[Finding]) -> String {
    let (c, h, _, _) = severity_counts(findings);
    let label = "tt-inspect";
    let status = match findings.len() {
        0 => "passing".to_string(),
        1 => "1 finding".to_string(),
        n => format!("{n} findings"),
    };
    let status_color = if findings.is_empty() {
        "#2ea043"
    } else if c > 0 || h > 0 {
        "#cf222e"
    } else {
        "#d29922"
    };

    // Estimate flat badge segment widths cleanly for 11px sans-serif text.
    let left_width: usize = (label.len() * 7 + 16).max(66);
    let right_width: usize = (status.len() * 7 + 16).max(58);
    let total_width = left_width + right_width;
    let left_x = left_width * 5;
    let right_x = left_width * 10 + right_width * 5;
    let left_text_len = (left_width.saturating_sub(12)) * 10;
    let right_text_len = (right_width.saturating_sub(12)) * 10;

    let escaped_label = escape_html(label);
    let escaped_status = escape_html(&status);
    let aria = format!("{escaped_label}: {escaped_status}");

    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{total_width}" height="20" role="img" aria-label="{aria}">
  <title>{aria}</title>
  <linearGradient id="tt-grad" x2="0" y2="100%">
    <stop offset="0" stop-color="#bbb" stop-opacity=".1"/>
    <stop offset="1" stop-opacity=".1"/>
  </linearGradient>
  <clipPath id="tt-clip">
    <rect width="{total_width}" height="20" rx="3" fill="#fff"/>
  </clipPath>
  <g clip-path="url(#tt-clip)">
    <rect width="{left_width}" height="20" fill="#181c22"/>
    <rect x="{left_width}" width="{right_width}" height="20" fill="{status_color}"/>
    <rect width="{total_width}" height="20" fill="url(#tt-grad)"/>
  </g>
  <g fill="#fff" text-anchor="middle" font-family="Verdana,Geneva,DejaVu Sans,sans-serif" text-rendering="geometricPrecision" font-size="110">
    <text aria-hidden="true" x="{left_x}" y="150" fill="#010101" fill-opacity=".3" transform="scale(.1)" textLength="{left_text_len}">{escaped_label}</text>
    <text x="{left_x}" y="140" transform="scale(.1)" fill="#fff" textLength="{left_text_len}">{escaped_label}</text>
    <text aria-hidden="true" x="{right_x}" y="150" fill="#010101" fill-opacity=".3" transform="scale(.1)" textLength="{right_text_len}">{escaped_status}</text>
    <text x="{right_x}" y="140" transform="scale(.1)" fill="#fff" textLength="{right_text_len}">{escaped_status}</text>
  </g>
</svg>
"##
    )
}

/// Render `findings` as a self-contained, zero-external-JS, dark
/// Instrument-styled single-file HTML5 audit report.
///
/// Every dynamic field (`rule_id`, `file`, `message`, `fix_hint`) is strictly
/// HTML-escaped to prevent XSS even when scanning untrusted repositories.
#[must_use]
pub fn format_html(findings: &[Finding]) -> String {
    let mut ordered: Vec<&Finding> = findings.iter().collect();
    ordered.sort_by(|a, b| {
        b.severity
            .weight()
            .cmp(&a.severity.weight())
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.rule_id.cmp(&b.rule_id))
    });

    let (crit, high, med, low) = severity_counts(findings);
    let autofixable_count = findings
        .iter()
        .filter(|f| is_rule_autofixable(&f.rule_id))
        .count();

    let mut per_rule: BTreeMap<&str, (Severity, usize)> = BTreeMap::new();
    for f in &ordered {
        per_rule
            .entry(f.rule_id.as_str())
            .and_modify(|(sev, cnt)| {
                if f.severity.weight() > sev.weight() {
                    *sev = f.severity;
                }
                *cnt += 1;
            })
            .or_insert((f.severity, 1));
    }
    let mut rule_rows: Vec<(&str, Severity, usize)> = per_rule
        .into_iter()
        .map(|(id, (sev, cnt))| (id, sev, cnt))
        .collect();
    rule_rows.sort_by(|a, b| {
        b.1.weight()
            .cmp(&a.1.weight())
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(b.0))
    });

    let (status_class, status_text) = if findings.is_empty() {
        ("status-pass", "PASSING".to_string())
    } else if crit > 0 || high > 0 {
        (
            "status-fail",
            format!(
                "{} FINDING{}",
                findings.len(),
                if findings.len() == 1 { "" } else { "S" }
            ),
        )
    } else {
        (
            "status-warn",
            format!(
                "{} FINDING{}",
                findings.len(),
                if findings.len() == 1 { "" } else { "S" }
            ),
        )
    };

    let mut rule_table_html = String::new();
    if rule_rows.is_empty() {
        let _ = write!(
            rule_table_html,
            r#"<tr><td colspan="4" class="empty-cell">No findings.</td></tr>"#,
        );
    } else {
        for (rule_id, sev, count) in &rule_rows {
            let sev_lbl = severity_label(*sev);
            let escaped_rule = escape_html(rule_id);
            let autofix_pill = if is_rule_autofixable(rule_id) {
                r#"<span class="pill pill-fix">Auto-fixable</span>"#
            } else {
                r#"<span class="pill pill-manual">Manual</span>"#
            };
            let _ = writeln!(
                rule_table_html,
                r#"<tr><td><code>{escaped_rule}</code></td><td><span class="sev sev-{sev_lbl}">{sev_lbl}</span></td><td class="num">{count}</td><td>{autofix_pill}</td></tr>"#
            );
        }
    }

    let mut findings_html = String::new();
    if ordered.is_empty() {
        let _ = write!(
            findings_html,
            r#"<div class="clean-banner"><strong>Clean scan</strong> — no findings.</div>"#,
        );
    } else {
        findings_html.push_str(
            r#"<div class="table-wrap"><table><thead><tr><th>Severity</th><th>Rule</th><th>Location</th><th>Message &amp; Fix Hint</th></tr></thead><tbody>"#,
        );
        for f in &ordered {
            let sev_lbl = severity_label(f.severity);
            let escaped_rule = escape_html(&f.rule_id);
            let escaped_loc = format!("{}:{}", escape_html(&f.file), f.line);
            let escaped_msg = escape_html(&f.message);
            let fix_badge = if is_rule_autofixable(&f.rule_id) {
                r#" <span class="pill pill-fix">auto-fix</span>"#
            } else {
                ""
            };
            let hint_html = match &f.fix_hint {
                Some(hint) if !hint.trim().is_empty() => {
                    format!(r#"<div class="fix-hint">Fix: {}</div>"#, escape_html(hint))
                }
                _ => String::new(),
            };
            let _ = writeln!(
                findings_html,
                r#"<tr><td><span class="sev sev-{sev_lbl}">{sev_lbl}</span></td><td><code>{escaped_rule}</code>{fix_badge}</td><td class="loc"><code>{escaped_loc}</code></td><td><div>{escaped_msg}</div>{hint_html}</td></tr>"#
            );
        }
        findings_html.push_str("</tbody></table></div>");
    }

    let version = escape_html(env!("CARGO_PKG_VERSION"));
    let total = findings.len();
    let autofix_rule_count = AUTOFIXABLE_RULE_IDS.len();

    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>TokenTrimmer Inspect Audit Report</title>
  <style>
    :root {{
      --bg: #0b0d10;
      --surface: #12161c;
      --surface-2: #181d25;
      --border: #242c38;
      --fg: #e6edf3;
      --muted: #8b949e;
      --crit: #f85149;
      --high: #f0883e;
      --med: #d29922;
      --low: #58a6ff;
      --ok: #3fb950;
      --mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, "Liberation Mono", monospace;
      --sans: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
    }}
    * {{ box-sizing: border-box; }}
    body {{
      margin: 0;
      padding: 32px 20px 64px;
      background: var(--bg);
      color: var(--fg);
      font-family: var(--sans);
      line-height: 1.5;
    }}
    .wrap {{ max-width: 1120px; margin: 0 auto; }}
    header {{
      display: flex;
      flex-wrap: wrap;
      align-items: center;
      justify-content: space-between;
      gap: 16px;
      padding-bottom: 20px;
      border-bottom: 1px solid var(--border);
      margin-bottom: 24px;
    }}
    .brand h1 {{ margin: 0; font-size: 20px; font-weight: 600; letter-spacing: -0.01em; }}
    .brand p {{ margin: 4px 0 0; color: var(--muted); font-size: 13px; font-family: var(--mono); }}
    .status-pill {{
      font-family: var(--mono);
      font-size: 12px;
      font-weight: 700;
      letter-spacing: 0.06em;
      padding: 6px 12px;
      border-radius: 999px;
      border: 1px solid transparent;
    }}
    .status-pass {{ color: var(--ok); background: rgba(63, 185, 80, 0.12); border-color: rgba(63, 185, 80, 0.35); }}
    .status-warn {{ color: var(--med); background: rgba(210, 153, 34, 0.12); border-color: rgba(210, 153, 34, 0.35); }}
    .status-fail {{ color: var(--crit); background: rgba(248, 81, 73, 0.12); border-color: rgba(248, 81, 73, 0.35); }}
    .kpi-grid {{
      display: grid;
      grid-template-columns: repeat(auto-fit, minmax(150px, 1fr));
      gap: 12px;
      margin-bottom: 24px;
    }}
    .kpi {{
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 10px;
      padding: 14px 16px;
    }}
    .kpi-label {{ font-size: 11px; text-transform: uppercase; letter-spacing: 0.08em; color: var(--muted); font-family: var(--mono); }}
    .kpi-val {{ font-size: 28px; font-weight: 700; font-family: var(--mono); margin-top: 6px; }}
    .kpi-crit .kpi-val {{ color: var(--crit); }}
    .kpi-high .kpi-val {{ color: var(--high); }}
    .kpi-med .kpi-val {{ color: var(--med); }}
    .kpi-low .kpi-val {{ color: var(--low); }}
    .kpi-fix .kpi-val {{ color: var(--ok); }}
    section {{ margin-top: 28px; }}
    h2 {{
      font-size: 14px;
      text-transform: uppercase;
      letter-spacing: 0.08em;
      color: var(--muted);
      font-family: var(--mono);
      margin: 0 0 12px;
    }}
    .cmd-grid {{
      display: grid;
      grid-template-columns: repeat(auto-fit, minmax(280px, 1fr));
      gap: 12px;
    }}
    .cmd-card {{
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 10px;
      padding: 12px 14px;
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 12px;
    }}
    .cmd-card code {{
      font-family: var(--mono);
      font-size: 13px;
      color: var(--fg);
      user-select: all;
      overflow-x: auto;
    }}
    .copy-btn {{
      background: var(--surface-2);
      color: var(--fg);
      border: 1px solid var(--border);
      border-radius: 6px;
      padding: 5px 10px;
      font-family: var(--mono);
      font-size: 11px;
      cursor: pointer;
      flex-shrink: 0;
    }}
    .copy-btn:hover {{ border-color: var(--ok); color: var(--ok); }}
    .table-wrap {{
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 10px;
      overflow-x: auto;
    }}
    table {{ width: 100%; border-collapse: collapse; font-size: 13px; }}
    th, td {{ text-align: left; padding: 10px 14px; border-bottom: 1px solid var(--border); vertical-align: top; }}
    th {{
      font-family: var(--mono);
      font-size: 11px;
      text-transform: uppercase;
      letter-spacing: 0.06em;
      color: var(--muted);
      background: var(--surface-2);
    }}
    tbody tr:last-child td {{ border-bottom: none; }}
    code {{ font-family: var(--mono); font-size: 12px; }}
    .num {{ font-family: var(--mono); font-weight: 600; }}
    .loc {{ white-space: nowrap; color: var(--muted); }}
    .sev {{
      display: inline-block;
      font-family: var(--mono);
      font-size: 11px;
      font-weight: 700;
      text-transform: uppercase;
      padding: 2px 8px;
      border-radius: 4px;
    }}
    .sev-critical {{ color: var(--crit); background: rgba(248, 81, 73, 0.14); }}
    .sev-high {{ color: var(--high); background: rgba(240, 136, 62, 0.14); }}
    .sev-medium {{ color: var(--med); background: rgba(210, 153, 34, 0.14); }}
    .sev-low {{ color: var(--low); background: rgba(88, 166, 255, 0.14); }}
    .pill {{
      display: inline-block;
      font-family: var(--mono);
      font-size: 11px;
      padding: 2px 8px;
      border-radius: 999px;
    }}
    .pill-fix {{ color: var(--ok); background: rgba(63, 185, 80, 0.14); border: 1px solid rgba(63, 185, 80, 0.3); }}
    .pill-manual {{ color: var(--muted); background: var(--surface-2); border: 1px solid var(--border); }}
    .fix-hint {{ margin-top: 6px; font-size: 12px; color: var(--muted); }}
    .clean-banner {{
      background: rgba(63, 185, 80, 0.08);
      border: 1px solid rgba(63, 185, 80, 0.35);
      color: var(--fg);
      border-radius: 10px;
      padding: 18px 20px;
      font-size: 14px;
    }}
    .empty-cell {{ color: var(--muted); text-align: center; padding: 18px; }}
    footer {{
      margin-top: 36px;
      padding-top: 16px;
      border-top: 1px solid var(--border);
      color: var(--muted);
      font-size: 12px;
      font-family: var(--mono);
    }}
  </style>
</head>
<body>
  <div class="wrap">
    <header>
      <div class="brand">
        <h1>TokenTrimmer Inspect &mdash; Static Audit Report</h1>
        <p>tt-inspect v{version} &middot; {autofix_rule_count} rules with automatic fixes</p>
      </div>
      <div class="status-pill {status_class}">{status_text}</div>
    </header>

    <div class="kpi-grid">
      <div class="kpi"><div class="kpi-label">Total Findings</div><div class="kpi-val">{total}</div></div>
      <div class="kpi kpi-crit"><div class="kpi-label">Critical</div><div class="kpi-val">{crit}</div></div>
      <div class="kpi kpi-high"><div class="kpi-label">High</div><div class="kpi-val">{high}</div></div>
      <div class="kpi kpi-med"><div class="kpi-label">Medium</div><div class="kpi-val">{med}</div></div>
      <div class="kpi kpi-low"><div class="kpi-label">Low</div><div class="kpi-val">{low}</div></div>
      <div class="kpi kpi-fix"><div class="kpi-label">Autofixable</div><div class="kpi-val">{autofixable_count}</div></div>
    </div>

    <section>
      <h2>Auto-Fix Commands</h2>
      <div class="cmd-grid">
        <div class="cmd-card">
          <code>tt-inspect . --fix-dry-run</code>
          <button type="button" class="copy-btn" data-cmd="tt-inspect . --fix-dry-run">Copy</button>
        </div>
        <div class="cmd-card">
          <code>tt-inspect . --fix</code>
          <button type="button" class="copy-btn" data-cmd="tt-inspect . --fix">Copy</button>
        </div>
      </div>
    </section>

    <section>
      <h2>Per-Rule Breakdown</h2>
      <div class="table-wrap">
        <table>
          <thead><tr><th>Rule</th><th>Severity</th><th>Count</th><th>Autofix</th></tr></thead>
          <tbody>
{rule_table_html}          </tbody>
        </table>
      </div>
    </section>

    <section>
      <h2>Findings ({total})</h2>
      {findings_html}
    </section>

    <footer>Generated offline by TokenTrimmer Inspect &middot; zero external dependencies</footer>
  </div>
  <script>
    document.querySelectorAll('.copy-btn').forEach(function (btn) {{
      btn.addEventListener('click', function () {{
        var cmd = btn.getAttribute('data-cmd') || '';
        if (navigator.clipboard && navigator.clipboard.writeText) {{
          navigator.clipboard.writeText(cmd).then(function () {{
            btn.textContent = 'Copied';
            setTimeout(function () {{ btn.textContent = 'Copy'; }}, 1500);
          }});
        }}
      }});
    }});
  </script>
</body>
</html>
"##
    )
}

/// Escape a GitHub Actions workflow-command message payload per the Actions
/// toolkit specification (`%` → `%25`, `\r` → `%0D`, `\n` → `%0A`).
fn escape_github_data(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '\r' => out.push_str("%0D"),
            '\n' => out.push_str("%0A"),
            other => out.push(other),
        }
    }
    out
}

/// Escape a GitHub Actions workflow-command parameter value (`file`, `title`,
/// etc.) per the Actions toolkit specification (`%`, `\r`, `\n`, `:`, `,`).
fn escape_github_property(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '\r' => out.push_str("%0D"),
            '\n' => out.push_str("%0A"),
            ':' => out.push_str("%3A"),
            ',' => out.push_str("%2C"),
            other => out.push(other),
        }
    }
    out
}

fn github_command_level(sev: Severity) -> &'static str {
    match sev {
        Severity::Critical | Severity::High => "error",
        Severity::Medium => "warning",
        Severity::Low => "notice",
    }
}

fn sort_findings_deterministic(findings: &[Finding]) -> Vec<&Finding> {
    let mut ordered: Vec<&Finding> = findings.iter().collect();
    ordered.sort_by(|a, b| {
        a.file
            .replace('\\', "/")
            .cmp(&b.file.replace('\\', "/"))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.rule_id.cmp(&b.rule_id))
            .then_with(|| b.severity.weight().cmp(&a.severity.weight()))
    });
    ordered
}

/// Render `findings` as native GitHub Actions workflow commands:
///
/// - `Critical` / `High` → `::error file=...,line=...,title=...::...`
/// - `Medium` → `::warning file=...,line=...,title=...::...`
/// - `Low` → `::notice file=...,line=...,title=...::...`
///
/// Strictly escapes `%`, `\r`, `\n` (and `:`, `,` inside parameter values) per
/// the GitHub Actions workflow command specification. Emits an empty string
/// when `findings` is empty.
#[must_use]
pub fn format_github(findings: &[Finding]) -> String {
    if findings.is_empty() {
        return String::new();
    }

    let ordered = sort_findings_deterministic(findings);
    let mut out = String::new();
    for f in ordered {
        let level = github_command_level(f.severity);
        let file = escape_github_property(&f.file.replace('\\', "/"));
        let line = f.line.max(1);
        let title = escape_github_property(&f.rule_id);
        let raw_msg = match f.fix_hint.as_deref().map(str::trim) {
            Some(hint) if !hint.is_empty() => format!("{} (Fix: {hint})", f.message),
            _ => f.message.clone(),
        };
        let msg = escape_github_data(&raw_msg);
        let _ = writeln!(
            out,
            "::{level} file={file},line={line},title={title}::{msg}"
        );
    }
    out
}

/// Render `findings` in grep/editor-friendly single-line format:
///
/// `path:line: [severity] rule_id: message`
///
/// Findings are sorted deterministically by `(file, line, rule_id)`. Emits an
/// empty string when `findings` is empty.
#[must_use]
pub fn format_compact(findings: &[Finding]) -> String {
    if findings.is_empty() {
        return String::new();
    }

    let ordered = sort_findings_deterministic(findings);
    let mut out = String::new();
    for f in ordered {
        let sev = severity_label(f.severity);
        let clean_msg = f.message.split_whitespace().collect::<Vec<_>>().join(" ");
        let _ = writeln!(
            out,
            "{}:{}: [{sev}] {}: {clean_msg}",
            f.file, f.line, f.rule_id
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(rule_id: &str, sev: Severity, file: &str, line: u32) -> Finding {
        Finding {
            rule_id: rule_id.into(),
            severity: sev,
            file: file.into(),
            line,
            message: format!("{rule_id} fired"),
            confidence: 0.9,
            fix_hint: Some("do the thing".into()),
        }
    }

    #[test]
    fn markdown_cells_neutralize_markup_quoted_from_source() {
        assert_eq!(
            escape_markdown_cell("x[`![a](http://e)`] | <img src=y>()"),
            "x\\[`![a](http://e)`] \\| &lt;img src=y>()"
        );
        assert_eq!(
            escape_markdown_cell("sets `a`[b](c)` <b>"),
            "sets `a`\\[b](c)\\` &lt;b>"
        );
        assert_eq!(
            escape_markdown_cell("`List<int>` stays code"),
            "`List<int>` stays code"
        );
        assert_eq!(
            escape_markdown_cell("see `https://a.b` https://e.x www.e.x @me"),
            "see `https://a.b` https:\u{200b}//e.x www\u{200b}.e.x @\u{200b}me"
        );
        // A file name is always a single code span, whatever it contains.
        assert_eq!(
            markdown_code_cell("a`[x](http://e)`|b.py:3"),
            r"`a'[x](http://e)'\|b.py:3`"
        );
        // A backslash in the source must not undo the escape that follows it.
        assert_eq!(escape_markdown_cell(r"a\[b](c)"), r"a\\\[b](c)");
    }

    #[test]
    fn sarif_level_mapping_covers_all_severities() {
        assert_eq!(sarif_level(Severity::Critical), "error");
        assert_eq!(sarif_level(Severity::High), "error");
        assert_eq!(sarif_level(Severity::Medium), "warning");
        assert_eq!(sarif_level(Severity::Low), "note");
    }

    #[test]
    fn sarif_has_required_top_level_fields() {
        let v: Value = serde_json::from_str(&format_sarif(&[])).expect("valid JSON");
        assert_eq!(v["version"], "2.1.0");
        let schema = v["$schema"].as_str().unwrap();
        assert!(
            schema.contains("sarif") && schema.contains("2.1.0"),
            "unexpected $schema: {schema}"
        );
        let driver = &v["runs"][0]["tool"]["driver"];
        assert_eq!(driver["name"], "TokenTrimmer Inspect");
        // Clean scan: valid empty-results SARIF, empty rules[].
        assert_eq!(v["runs"][0]["results"].as_array().unwrap().len(), 0);
        assert_eq!(driver["rules"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn sarif_maps_a_finding_to_a_result_and_rule() {
        let f = finding("model-deprecated", Severity::High, "src/app.py", 42);
        let v: Value = serde_json::from_str(&format_sarif(&[f])).expect("valid JSON");

        // tool.driver.rules[] carries the rule, mapped from its severity.
        let rules = v["runs"][0]["tool"]["driver"]["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0]["id"], "model-deprecated");
        assert_eq!(rules[0]["defaultConfiguration"]["level"], "error");

        // The result mirrors ruleId + level + physicalLocation.
        let results = v["runs"][0]["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        let r = &results[0];
        assert_eq!(r["ruleId"], "model-deprecated");
        assert_eq!(r["level"], "error");
        assert_eq!(r["message"]["text"], "model-deprecated fired");
        let loc = &r["locations"][0]["physicalLocation"];
        assert_eq!(loc["artifactLocation"]["uri"], "src/app.py");
        assert_eq!(loc["region"]["startLine"], 42);
        // Extras land in properties.
        assert_eq!(r["properties"]["fixHint"], "do the thing");
        assert!(r["properties"]["confidence"].as_f64().unwrap() > 0.0);
    }

    #[test]
    fn sarif_dedups_rules_and_keeps_worst_severity() {
        // Same rule fires twice at different severities; rules[] has one entry
        // at the worst (error) level, results[] has both.
        let findings = vec![
            finding("dup-rule", Severity::Low, "a.py", 1),
            finding("dup-rule", Severity::Critical, "b.py", 2),
        ];
        let v: Value = serde_json::from_str(&format_sarif(&findings)).expect("valid JSON");
        let rules = v["runs"][0]["tool"]["driver"]["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 1, "duplicate rule_id collapses to one rule");
        assert_eq!(rules[0]["defaultConfiguration"]["level"], "error");
        assert_eq!(v["runs"][0]["results"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn sarif_clamps_zero_line_to_one() {
        // SARIF requires region.startLine >= 1; a 0-line finding must not emit 0.
        let f = finding("r", Severity::Medium, "x.py", 0);
        let v: Value = serde_json::from_str(&format_sarif(&[f])).expect("valid JSON");
        let line = v["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["region"]
            ["startLine"]
            .as_u64()
            .unwrap();
        assert_eq!(line, 1);
    }

    #[test]
    fn markdown_zero_findings_is_clean_single_line() {
        let md = format_markdown(&[]);
        assert_eq!(md, "No static-analysis issues found.\n");
    }

    #[test]
    fn markdown_orders_mixed_severities_and_renders_table() {
        let findings = vec![
            finding("low-rule", Severity::Low, "src/c.py", 12),
            finding("crit-rule", Severity::Critical, "src/a.py", 4),
            finding("med-rule", Severity::Medium, "src/b.py", 8),
            finding("high-rule", Severity::High, "src/d.py", 20),
        ];
        let md = format_markdown(&findings);
        assert!(md.contains("**4** finding(s) (1 critical · 1 high · 1 medium · 1 low)"));
        assert!(md.contains("| Severity | Rule | Location | Message |"));
        let crit_pos = md.find("`crit-rule`").expect("crit present");
        let high_pos = md.find("`high-rule`").expect("high present");
        let med_pos = md.find("`med-rule`").expect("med present");
        let low_pos = md.find("`low-rule`").expect("low present");
        assert!(crit_pos < high_pos && high_pos < med_pos && med_pos < low_pos);
        assert!(md.contains("`src/a.py:4`"));
        assert!(md.contains("_Fix: do the thing_"));
    }

    #[test]
    fn markdown_truncates_after_25_findings_prioritizing_highest_severity() {
        let mut findings = Vec::new();
        for i in 0..28u32 {
            let sev = if i == 27 {
                Severity::Critical
            } else if i % 2 == 0 {
                Severity::Low
            } else {
                Severity::High
            };
            findings.push(finding(&format!("rule-{i:02}"), sev, "src/app.py", i + 1));
        }
        let md = format_markdown(&findings);
        assert!(md.contains("...and 3 more findings"));
        // The critical finding added last must appear first in the top 25.
        assert!(md.contains("`rule-27`"));
        // Exactly 25 table data rows (excluding header + separator).
        let table_rows = md
            .lines()
            .filter(|l| {
                l.starts_with("| 🔴")
                    || l.starts_with("| 🟠")
                    || l.starts_with("| 🟡")
                    || l.starts_with("| 🔵")
            })
            .count();
        assert_eq!(table_rows, 25);
    }

    #[test]
    fn json_format_includes_autofixable_and_fix_command_and_preserves_finding_compat() {
        let findings = vec![
            finding("model-deprecated", Severity::Medium, "src/app.py", 12),
            finding(
                "agent-no-termination-condition",
                Severity::Critical,
                "src/loop.py",
                5,
            ),
        ];
        let raw = format_json(&findings);
        let parsed: Value = serde_json::from_str(&raw).expect("valid JSON");
        let arr = parsed.as_array().expect("top-level JSON array");
        assert_eq!(arr.len(), 2);

        assert_eq!(arr[0]["rule_id"], "model-deprecated");
        assert_eq!(arr[0]["autofixable"], true);
        assert_eq!(arr[0]["fix_command"], "tt-inspect src/app.py --fix");

        assert_eq!(arr[1]["rule_id"], "agent-no-termination-condition");
        assert_eq!(arr[1]["autofixable"], false);
        assert!(arr[1].get("fix_command").is_none());

        // Backwards compatibility: consumers deserializing Vec<Finding> continue to work.
        let round_tripped: Vec<Finding> =
            serde_json::from_str(&raw).expect("must deserialize back to Vec<Finding>");
        assert_eq!(round_tripped.len(), 2);
        assert_eq!(round_tripped[0].rule_id, "model-deprecated");
    }

    #[test]
    fn sarif_includes_autofixable_property_and_attaches_deterministic_fixes() {
        let findings = vec![
            finding("model-deprecated", Severity::Medium, "src/app.py", 4),
            finding("prompt-bloated-system", Severity::High, "src/app.py", 10),
        ];

        // Plain SARIF carries properties.autofixable without fixes[].
        let plain: Value = serde_json::from_str(&format_sarif(&findings)).expect("valid SARIF");
        let plain_results = plain["runs"][0]["results"].as_array().unwrap();
        assert_eq!(plain_results[0]["properties"]["autofixable"], true);
        assert!(plain_results[0].get("fixes").is_none());
        assert_eq!(plain_results[1]["properties"]["autofixable"], false);

        // With dry-run fixes attached, standard SARIF result.fixes + artifactChanges appear.
        let fixes = vec![SarifResultFix {
            finding_index: 0,
            description: "replace deprecated model with gpt-5.4".to_string(),
            artifact_changes: vec![SarifArtifactChange {
                artifact_uri: "src/app.py".to_string(),
                replacements: vec![SarifReplacement {
                    start_line: 4,
                    start_column: 11,
                    end_line: 4,
                    end_column: 25,
                    char_offset: 48,
                    char_length: 14,
                    inserted_text: "\"gpt-5.4\"".to_string(),
                }],
            }],
        }];
        let with_fixes: Value =
            serde_json::from_str(&format_sarif_with_fixes(&findings, &fixes)).expect("valid SARIF");
        let results = with_fixes["runs"][0]["results"].as_array().unwrap();
        let attached = results[0]["fixes"].as_array().expect("fixes attached");
        assert_eq!(attached.len(), 1);
        assert_eq!(
            attached[0]["description"]["text"],
            "replace deprecated model with gpt-5.4"
        );
        let change = &attached[0]["artifactChanges"][0];
        assert_eq!(change["artifactLocation"]["uri"], "src/app.py");
        let repl = &change["replacements"][0];
        assert_eq!(repl["deletedRegion"]["startLine"], 4);
        assert_eq!(repl["deletedRegion"]["startColumn"], 11);
        assert_eq!(repl["deletedRegion"]["charOffset"], 48);
        assert_eq!(repl["deletedRegion"]["charLength"], 14);
        assert_eq!(repl["insertedContent"]["text"], "\"gpt-5.4\"");
        assert!(results[1].get("fixes").is_none());
    }

    #[test]
    fn html_report_renders_kpis_tables_commands_and_escapes_xss() {
        let clean = format_html(&[]);
        assert!(clean.starts_with("<!DOCTYPE html>"));
        assert!(clean.contains("PASSING"));
        assert!(clean.contains("No findings."));
        assert!(clean.contains("tt-inspect . --fix-dry-run"));
        assert!(clean.contains("tt-inspect . --fix"));
        assert!(!clean.contains("<script src="));
        assert!(!clean.contains("<link rel="));

        let xss_finding = Finding {
            rule_id: "model-deprecated".to_string(),
            severity: Severity::Critical,
            file: r#"src/<img src=x onerror="alert(1)">.py"#.to_string(),
            line: 7,
            message: r#"Bad <script>alert('xss')</script> & "quote""#.to_string(),
            confidence: 0.95,
            fix_hint: Some(r#"Use <gpt-5.4> & 'safe'"#.to_string()),
        };
        let manual_finding = finding("prompt-bloated-system", Severity::Medium, "src/b.ts", 20);
        let html = format_html(&[xss_finding, manual_finding]);

        // Zero unescaped XSS payloads anywhere in the rendered HTML.
        assert!(!html.contains("<script>alert("));
        assert!(!html.contains("<img src=x"));
        assert!(html.contains("&lt;script&gt;alert(&#39;xss&#39;)&lt;/script&gt;"));
        assert!(html.contains("&lt;img src=x onerror=&quot;alert(1)&quot;&gt;.py:7"));
        assert!(html.contains("Use &lt;gpt-5.4&gt; &amp; &#39;safe&#39;"));

        // KPIs + breakdown + autofix badge present.
        assert!(html.contains("2 FINDINGS"));
        assert!(html.contains("Auto-fixable"));
        assert!(html.contains("Manual"));
        assert!(html.contains("model-deprecated"));
        assert!(html.contains("prompt-bloated-system"));
    }

    #[test]
    fn badge_format_matches_shields_io_endpoint_schema() {
        let clean: Value = serde_json::from_str(&format_badge(&[])).expect("valid JSON");
        assert_eq!(clean["schemaVersion"], 1);
        assert_eq!(clean["label"], "tt-inspect");
        assert_eq!(clean["message"], "passing");
        assert_eq!(clean["color"], "brightgreen");

        let yellow_findings = vec![
            finding("r1", Severity::Medium, "a.py", 1),
            finding("r2", Severity::Low, "b.py", 2),
        ];
        let yellow: Value =
            serde_json::from_str(&format_badge(&yellow_findings)).expect("valid JSON");
        assert_eq!(yellow["schemaVersion"], 1);
        assert_eq!(yellow["label"], "tt-inspect");
        assert_eq!(yellow["message"], "1 medium, 1 low");
        assert_eq!(yellow["color"], "yellow");

        let red_findings = vec![
            finding("r1", Severity::Critical, "a.py", 1),
            finding("r2", Severity::High, "b.py", 2),
            finding("r3", Severity::High, "c.py", 3),
        ];
        let red: Value = serde_json::from_str(&format_badge(&red_findings)).expect("valid JSON");
        assert_eq!(red["schemaVersion"], 1);
        assert_eq!(red["label"], "tt-inspect");
        assert_eq!(red["message"], "1 critical, 2 high");
        assert_eq!(red["color"], "red");
    }

    #[test]
    fn svg_badge_is_valid_self_contained_svg_for_passing_and_findings() {
        let passing = format_svg(&[]);
        assert!(passing.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\""));
        assert!(passing.trim_end().ends_with("</svg>"));
        assert!(passing.contains("<title>tt-inspect: passing</title>"));
        assert!(passing.contains(">tt-inspect</text>"));
        assert!(passing.contains(">passing</text>"));
        assert!(passing.contains("#2ea043"));

        let one = format_svg(&[finding("r1", Severity::Medium, "a.py", 1)]);
        assert!(one.contains("<title>tt-inspect: 1 finding</title>"));
        assert!(one.contains(">1 finding</text>"));
        assert!(one.contains("#d29922"));

        let multi = format_svg(&[
            finding("r1", Severity::High, "a.py", 1),
            finding("r2", Severity::Low, "b.py", 2),
        ]);
        assert!(multi.contains("<title>tt-inspect: 2 findings</title>"));
        assert!(multi.contains(">2 findings</text>"));
        assert!(multi.contains("#cf222e"));
    }

    #[test]
    fn autofixable_rule_ids_has_twenty_five_unique_entries() {
        assert_eq!(AUTOFIXABLE_RULE_IDS.len(), 25);
        let unique: std::collections::BTreeSet<&str> =
            AUTOFIXABLE_RULE_IDS.iter().copied().collect();
        assert_eq!(unique.len(), 25);
        assert!(is_rule_autofixable("model-deprecated"));
        assert!(is_rule_autofixable("lib-anthropic-sdk-no-cache-control"));
        assert!(is_rule_autofixable("prompt-volatile-in-system-prompt"));
        assert!(is_rule_autofixable("openai-stream-missing-include-usage"));
        assert!(is_rule_autofixable("model-thinking-budget-excessive"));
        assert!(is_rule_autofixable(
            "cache-openai-prompt-cache-retention-eligible"
        ));
        assert!(is_rule_autofixable(
            "openai-reasoning-deprecated-max-tokens"
        ));
        assert!(is_rule_autofixable("vercel-ai-unbounded-tool-steps"));
        assert!(is_rule_autofixable("vercel-ai-anthropic-cache-missing"));
        assert!(is_rule_autofixable("langgraph-recursion-limit-unbounded"));
        assert!(is_rule_autofixable("gemini-cached-content-excessive-ttl"));
        assert!(is_rule_autofixable("openai-responses-unbounded-tool-calls"));
        assert!(is_rule_autofixable("openai-web-search-high-context-size"));
        assert!(is_rule_autofixable("anthropic-effort-max-or-high"));
        assert!(is_rule_autofixable(
            "cache-openai-volatile-prompt-cache-key"
        ));
        assert!(is_rule_autofixable("prompt-dynamic-prefix-breaks-cache"));
        assert!(!is_rule_autofixable("output-no-max-tokens"));
        assert!(!is_rule_autofixable("agent-sdk-unbounded-turns-or-budget"));
        assert!(!is_rule_autofixable(
            "mcp-unfiltered-list-tools-passthrough"
        ));
    }

    #[test]
    fn github_format_maps_severities_sorts_deterministically_and_escapes_spec_chars() {
        assert_eq!(format_github(&[]), "");

        let findings = vec![
            Finding {
                rule_id: "low-rule".to_string(),
                severity: Severity::Low,
                file: "src/z.py".to_string(),
                line: 9,
                message: "Low note".to_string(),
                confidence: 0.9,
                fix_hint: None,
            },
            Finding {
                rule_id: "crit:rule,1%".to_string(),
                severity: Severity::Critical,
                file: "src\\dir,1:2%3\r\n.py".to_string(),
                line: 0,
                message: "Save 50%\r\nNext line".to_string(),
                confidence: 0.95,
                fix_hint: Some("Use 100%\nfix".to_string()),
            },
            finding("high-rule", Severity::High, "src/a.py", 12),
            finding("med-rule", Severity::Medium, "src/b.py", 3),
        ];

        let out = format_github(&findings);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 4);

        // Sorted deterministically by (file, line, rule_id).
        assert_eq!(
            lines[0],
            "::error file=src/a.py,line=12,title=high-rule::high-rule fired (Fix: do the thing)"
        );
        assert_eq!(
            lines[1],
            "::warning file=src/b.py,line=3,title=med-rule::med-rule fired (Fix: do the thing)"
        );
        assert_eq!(
            lines[2],
            "::error file=src/dir%2C1%3A2%253%0D%0A.py,line=1,title=crit%3Arule%2C1%25::Save 50%25%0D%0ANext line (Fix: Use 100%25%0Afix)"
        );
        assert_eq!(
            lines[3],
            "::notice file=src/z.py,line=9,title=low-rule::Low note"
        );
    }

    #[test]
    fn compact_format_emits_sorted_single_line_grep_entries() {
        assert_eq!(format_compact(&[]), "");

        let findings = vec![
            Finding {
                rule_id: "r-b".to_string(),
                severity: Severity::Medium,
                file: "src/b.ts".to_string(),
                line: 20,
                message: "Line one\n  line two\r\nline three".to_string(),
                confidence: 0.9,
                fix_hint: Some("ignored in compact".to_string()),
            },
            finding("r-a", Severity::Critical, "src/a.py", 4),
            finding("r-c", Severity::High, "src/a.py", 15),
            finding("r-d", Severity::Low, "src/a.py", 4),
        ];

        let out = format_compact(&findings);
        assert_eq!(
            out,
            concat!(
                "src/a.py:4: [critical] r-a: r-a fired\n",
                "src/a.py:4: [low] r-d: r-d fired\n",
                "src/a.py:15: [high] r-c: r-c fired\n",
                "src/b.ts:20: [medium] r-b: Line one line two line three\n",
            )
        );
    }
}
