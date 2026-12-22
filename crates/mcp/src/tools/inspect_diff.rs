//! `inspect_diff` — in-memory TokenTrimmer Inspect static analysis + optional
//! deterministic AST-verified autofix on proposed file contents.
//!
//! Runs directly against `tt_inspect_cli::fix::default_engine().scan_source(...)`
//! in memory using the caller's logical `file_path` — never creating temp files
//! or leaking `/tmp/...` paths into findings, and honoring inline
//! `# tt-inspect-ignore` / `// tt-inspect-ignore` / `<!-- tt-inspect-ignore -->`
//! directives identically to CLI and LSP.

use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tt_inspect_cli::fix::{
    default_engine, engine_with_filter, fix_source_with_filter, FixOptions, TextEdit,
    SUPPORTED_AUTOFIX_RULES,
};
use tt_inspect_core::{Engine, Finding, Language};
use tt_inspect_rules_tier1::catalog::{lookup_rule, RuleFilter};

use crate::error::McpError;
use crate::protocol::ToolDef;
use crate::tools::Tool;

const MIN_DEFAULT_MAX_TOKENS: u32 = 1;
const MAX_DEFAULT_MAX_TOKENS: u32 = 200_000;
const RULE_OUTPUT_NO_MAX_TOKENS: &str = "output-no-max-tokens";

/// Guardrails for the pure-Rust in-memory LCS line diff so huge files never
/// allocate excessive DP tables or stall an MCP call.
const MAX_LCS_LINES: usize = 5_000;
const MAX_LCS_CELLS: usize = 4_000_000;

pub struct InspectDiffTool;

fn shared_engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(default_engine)
}

/// Sanitize a caller-supplied file extension into a short alphanumeric token.
///
/// The extension only steers language detection, so we keep it to
/// ASCII-alphanumeric and cap its length — a caller can't inject path or
/// suffix surprises through `file_path`.
fn sanitize_ext(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(16)
        .collect()
}

/// Run the supplied `engine`'s rules in memory against `source` using the
/// caller's logical `logical_path` (no temp files written to disk). Honors
/// inline `tt-inspect-ignore` directives identically to CLI and LSP, and
/// returns deduplicated findings sorted deterministically by
/// `(file, line, rule_id)`.
fn scan_source_in_memory(
    engine: &Engine,
    source: &str,
    lang: Language,
    logical_path: &str,
) -> Vec<Finding> {
    let raw = engine.scan_source(source, lang, logical_path);
    let mut findings = Vec::with_capacity(raw.len());
    let mut seen: HashSet<(String, u32, String)> = HashSet::new();
    for f in raw {
        if seen.insert((f.file.clone(), f.line, f.rule_id.clone())) {
            findings.push(f);
        }
    }
    findings
}

fn build_rule_summaries(findings: &[Finding]) -> BTreeMap<String, Value> {
    let mut summaries = BTreeMap::new();
    for f in findings {
        if summaries.contains_key(&f.rule_id) {
            continue;
        }
        if let Some(meta) = lookup_rule(&f.rule_id) {
            summaries.insert(
                f.rule_id.clone(),
                json!({
                    "title": meta.title,
                    "why_it_costs_money": meta.why_it_costs_money,
                    "how_to_fix": meta.how_to_fix,
                    "autofixable": meta.autofixable,
                }),
            );
        }
    }
    summaries
}

fn count_autofixable(findings: &[Finding], lang: Language, fix_opts: FixOptions) -> usize {
    if !matches!(
        lang,
        Language::Python | Language::Typescript | Language::Javascript
    ) {
        return 0;
    }
    let opt_in_max_tokens = fix_opts.default_max_tokens.is_some_and(|n| n > 0);
    findings
        .iter()
        .filter(|f| {
            let id = f.rule_id.as_str();
            SUPPORTED_AUTOFIX_RULES.contains(&id)
                || (opt_in_max_tokens && id == RULE_OUTPUT_NO_MAX_TOKENS)
        })
        .count()
}

fn split_lines_normalized(s: &str) -> Vec<&str> {
    s.lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

fn merge_sorted_lines_to_ranges(lines: &[u32]) -> Vec<(u32, u32)> {
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for &line in lines {
        if let Some(last) = ranges.last_mut() {
            if line <= last.1.saturating_add(1) {
                last.1 = last.1.max(line);
                continue;
            }
        }
        ranges.push((line, line));
    }
    ranges
}

/// Compute sorted, merged inclusive 1-based `(start, end)` line ranges in
/// `proposed` that were added or modified relative to `original`, purely in
/// memory with zero external crates.
///
/// Trims common prefix/suffix lines first, then runs exact LCS over the middle
/// diff region. For huge files exceeding [`MAX_LCS_LINES`] or
/// [`MAX_LCS_CELLS`] in the changed middle region, safely falls back to the
/// conservative trimmed middle span so huge files never OOM and never miss a
/// changed line.
fn compute_changed_line_ranges(original: &str, proposed: &str) -> Vec<(u32, u32)> {
    let old_lines = split_lines_normalized(original);
    let new_lines = split_lines_normalized(proposed);

    let mut prefix = 0usize;
    let min_len = old_lines.len().min(new_lines.len());
    while prefix < min_len && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (old_lines.len() - prefix)
        && suffix < (new_lines.len() - prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];
    let m = old_mid.len();
    let n = new_mid.len();

    if n == 0 {
        // Identical files or pure deletion: no lines in `proposed` were added/modified.
        return Vec::new();
    }

    let full_mid_range = || vec![((prefix + 1) as u32, (prefix + n) as u32)];

    if m == 0 {
        // Pure insertion of `n` lines at `prefix`.
        return full_mid_range();
    }

    // Safe fallback for huge files / huge middle regions.
    if m > MAX_LCS_LINES || n > MAX_LCS_LINES || m.saturating_mul(n) > MAX_LCS_CELLS {
        return full_mid_range();
    }

    let cols = n + 1;
    let mut dp = vec![0u16; (m + 1) * cols];
    for i in (0..m).rev() {
        let row = i * cols;
        let next_row = (i + 1) * cols;
        for j in (0..n).rev() {
            dp[row + j] = if old_mid[i] == new_mid[j] {
                dp[next_row + j + 1] + 1
            } else {
                dp[next_row + j].max(dp[row + j + 1])
            };
        }
    }

    let mut changed: Vec<u32> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < m && j < n {
        if old_mid[i] == new_mid[j] {
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            i += 1;
        } else {
            changed.push((prefix + j + 1) as u32);
            j += 1;
        }
    }
    while j < n {
        changed.push((prefix + j + 1) as u32);
        j += 1;
    }

    merge_sorted_lines_to_ranges(&changed)
}

fn line_in_ranges(line: u32, ranges: &[(u32, u32)]) -> bool {
    ranges
        .iter()
        .any(|&(start, end)| line >= start && line <= end)
}

fn byte_offset_to_1based_line(source: &str, byte_offset: usize) -> u32 {
    let clamped = byte_offset.min(source.len());
    source[..clamped].bytes().filter(|&b| b == b'\n').count() as u32 + 1
}

/// Shift/expand 1-based changed line ranges to account for lines added or
/// removed by `applied_edits`, matching `tt_inspect_cli::git_diff`.
fn adjust_ranges_for_edits(
    source: &str,
    ranges: &[(u32, u32)],
    edits: &[TextEdit],
) -> Vec<(u32, u32)> {
    let edit_deltas: Vec<(u32, u32, i64)> = edits
        .iter()
        .map(|edit| {
            let start_line = byte_offset_to_1based_line(source, edit.start);
            let end_line = byte_offset_to_1based_line(source, edit.end);
            let orig_newlines = source[edit.start.min(source.len())..edit.end.min(source.len())]
                .bytes()
                .filter(|&b| b == b'\n')
                .count() as i64;
            let new_newlines = edit.replacement.bytes().filter(|&b| b == b'\n').count() as i64;
            (start_line, end_line, new_newlines - orig_newlines)
        })
        .collect();

    ranges
        .iter()
        .map(|&(h_start, h_end)| {
            let start_shift: i64 = edit_deltas
                .iter()
                .filter(|&&(_, e_end, _)| e_end < h_start)
                .map(|&(_, _, d)| d)
                .sum();
            let end_shift: i64 = edit_deltas
                .iter()
                .filter(|&&(e_start, _, _)| e_start <= h_end)
                .map(|&(_, _, d)| d)
                .sum();
            let new_start = (i64::from(h_start) + start_shift).max(1) as u32;
            let new_end = (i64::from(h_end) + end_shift).max(i64::from(new_start)) as u32;
            (new_start, new_end)
        })
        .collect()
}

#[derive(Deserialize)]
struct Input {
    file_path: String,
    proposed_content: String,
    #[serde(default)]
    original_content: Option<String>,
    #[serde(default)]
    changed_only: Option<bool>,
    #[serde(default)]
    autofix: Option<bool>,
    #[serde(default)]
    default_max_tokens: Option<u32>,
    #[serde(default)]
    only_rules: Option<Vec<String>>,
    #[serde(default)]
    exclude_rules: Option<Vec<String>>,
    #[serde(default)]
    experimental: bool,
}

#[derive(Serialize)]
struct AppliedEditJson {
    rule_id: String,
    description: String,
    start: usize,
    end: usize,
    replacement: String,
}

#[derive(Serialize)]
struct SkippedManualJson {
    file: String,
    line: u32,
    rule_id: String,
    reason: String,
}

#[async_trait]
impl Tool for InspectDiffTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "inspect_diff",
            description: "Run TokenTrimmer Inspect Tier-1 rules in memory against proposed file \
                content before writing, honoring inline `tt-inspect-ignore` directives identically \
                to CLI and LSP. Returns findings (severity, rule_id, line, message, fix_hint) \
                using the caller's logical file_path. Pass `original_content` + `changed_only: true` \
                to scope findings and autofixes strictly to newly added/modified lines in memory. \
                Set `autofix: true` (and optional `default_max_tokens` to opt in to \
                `output-no-max-tokens` autofix) to compute AST-verified deterministic patches \
                (`fixed_content`, `unified_diff`, `applied_edits`, `remaining_findings`). \
                100% offline — no temp files or API key required.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file_path": {
                        "type": "string",
                        "description": "Logical repository-relative file path (e.g. 'src/agent.py' or 'lib/llm.ts')."
                    },
                    "proposed_content": {
                        "type": "string",
                        "description": "Full proposed file content to analyze (and optionally autofix)."
                    },
                    "original_content": {
                        "type": "string",
                        "description": "Optional pre-edit file content. When paired with `changed_only: true`, findings and autofixes are scoped purely in memory to lines added or modified in `proposed_content`."
                    },
                    "changed_only": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true and `original_content` is provided, report and autofix only findings intersecting lines added or modified relative to `original_content`."
                    },
                    "autofix": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, apply deterministic AST-verified autofixes in memory and return fixed_content, unified_diff, applied_edits, and remaining_findings."
                    },
                    "default_max_tokens": {
                        "type": "integer",
                        "minimum": MIN_DEFAULT_MAX_TOKENS,
                        "maximum": MAX_DEFAULT_MAX_TOKENS,
                        "description": "Optional positive token cap (1..=200000). When set with `autofix: true`, enables opt-in autofix for `output-no-max-tokens` findings."
                    },
                    "only_rules": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional allowlist of Tier-1 rule IDs to scan and autofix (e.g. ['model-deprecated', 'output-n-greater-than-one']). Unknown IDs fail with a suggestion."
                    },
                    "exclude_rules": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional denylist of Tier-1 rule IDs to skip during scanning and autofix. Unknown IDs fail with a suggestion."
                    },
                    "experimental": {
                        "type": "boolean",
                        "default": false,
                        "description": "Also run the experimental rules. They point at possible savings but can be wrong; the default rules report only documented failures and charges."
                    }
                },
                "required": ["file_path", "proposed_content"]
            }),
        }
    }

    async fn call(&self, params: Value) -> Result<Value, McpError> {
        let inp: Input =
            serde_json::from_value(params).map_err(|e| McpError::InvalidParams(e.to_string()))?;

        if let Some(limit) = inp.default_max_tokens {
            if !(MIN_DEFAULT_MAX_TOKENS..=MAX_DEFAULT_MAX_TOKENS).contains(&limit) {
                return Err(McpError::InvalidParams(format!(
                    "default_max_tokens must be between {MIN_DEFAULT_MAX_TOKENS} and {MAX_DEFAULT_MAX_TOKENS} (got {limit})"
                )));
            }
        }
        let fix_opts = FixOptions {
            default_max_tokens: inp.default_max_tokens,
        };

        let only_vec = inp.only_rules.unwrap_or_default();
        let exclude_vec = inp.exclude_rules.unwrap_or_default();
        let rule_filter = RuleFilter::with_options(only_vec, exclude_vec, inp.experimental)
            .map_err(McpError::InvalidParams)?;
        let rule_filter = (!rule_filter.is_empty()).then_some(rule_filter);

        let raw_ext = std::path::Path::new(&inp.file_path)
            .extension()
            .and_then(|x| x.to_str())
            .unwrap_or("");
        let ext = sanitize_ext(raw_ext);

        // Resolve the language the engine would assign this file up front. If
        // it's one inspect doesn't scan, return an explicit reason rather than a
        // bare empty findings list — otherwise the caller can't tell "clean"
        // from "silently skipped because .txt isn't a scanned language". Uses
        // the same source-of-truth mapping the directory walker uses.
        let Some(lang) = Language::from_extension(&ext) else {
            return Ok(json!({
                "findings": [],
                "rule_summaries": {},
                "scanned": false,
                "detected_language": Value::Null,
                "autofixable_count": 0,
                "reason": format!(
                    "inspect does not scan '{}' — supported extensions: \
                     .py, .ts/.tsx, .js/.jsx/.mjs/.cjs, .md",
                    inp.file_path
                ),
            }));
        };

        let filtered_engine = rule_filter.as_ref().map(engine_with_filter);
        let engine: &Engine = filtered_engine.as_ref().unwrap_or_else(|| shared_engine());

        let all_findings =
            scan_source_in_memory(engine, &inp.proposed_content, lang, &inp.file_path);

        let changed_ranges: Option<Vec<(u32, u32)>> = if inp.changed_only.unwrap_or(false) {
            inp.original_content
                .as_deref()
                .map(|orig| compute_changed_line_ranges(orig, &inp.proposed_content))
        } else {
            None
        };

        let (findings, suppressed_unchanged_count) = match &changed_ranges {
            Some(ranges) => {
                let total = all_findings.len();
                let filtered: Vec<Finding> = all_findings
                    .into_iter()
                    .filter(|f| line_in_ranges(f.line, ranges))
                    .collect();
                let suppressed = total.saturating_sub(filtered.len());
                (filtered, Some(suppressed))
            }
            None => (all_findings, None),
        };

        let autofixable_count = count_autofixable(&findings, lang, fix_opts);
        let rule_summaries = build_rule_summaries(&findings);

        let mut response = if inp.autofix.unwrap_or(false) {
            let outcome = fix_source_with_filter(
                &inp.proposed_content,
                lang,
                &inp.file_path,
                &findings,
                fix_opts,
                rule_filter.as_ref(),
            );
            let remaining_findings = if !outcome.applied_edits.is_empty()
                && outcome.fixed != inp.proposed_content
            {
                let rescanned = scan_source_in_memory(engine, &outcome.fixed, lang, &inp.file_path);
                match &changed_ranges {
                    Some(ranges) => {
                        let adjusted = adjust_ranges_for_edits(
                            &inp.proposed_content,
                            ranges,
                            &outcome.applied_edits,
                        );
                        rescanned
                            .into_iter()
                            .filter(|f| line_in_ranges(f.line, &adjusted))
                            .collect()
                    }
                    None => rescanned,
                }
            } else {
                findings.clone()
            };
            let applied_edits: Vec<AppliedEditJson> = outcome
                .applied_edits
                .into_iter()
                .map(|e| AppliedEditJson {
                    rule_id: e.rule_id,
                    description: e.description,
                    start: e.start,
                    end: e.end,
                    replacement: e.replacement,
                })
                .collect();
            let skipped_manual: Vec<SkippedManualJson> = outcome
                .skipped_manual
                .into_iter()
                .map(|s| SkippedManualJson {
                    file: s.file,
                    line: s.line,
                    rule_id: s.rule_id,
                    reason: s.reason,
                })
                .collect();

            json!({
                "findings": findings,
                "rule_summaries": rule_summaries,
                "scanned": true,
                "detected_language": lang,
                "autofixable_count": autofixable_count,
                "fixed_content": outcome.fixed,
                "unified_diff": outcome.diff,
                "applied_edits": applied_edits,
                "remaining_findings": remaining_findings,
                "skipped_manual": skipped_manual,
                "rolled_back_on_syntax_error": outcome.rolled_back_on_syntax_error,
            })
        } else {
            json!({
                "findings": findings,
                "rule_summaries": rule_summaries,
                "scanned": true,
                "detected_language": lang,
                "autofixable_count": autofixable_count,
            })
        };

        if let Some(suppressed) = suppressed_unchanged_count {
            if let Some(obj) = response.as_object_mut() {
                obj.insert("changed_lines_scoped".to_string(), json!(true));
                obj.insert("suppressed_unchanged_count".to_string(), json!(suppressed));
            }
        }

        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::{compute_changed_line_ranges, sanitize_ext, InspectDiffTool};
    use crate::tools::Tool;
    use serde_json::json;

    #[tokio::test]
    async fn unsupported_language_returns_reason_not_silent_empty() {
        let out = InspectDiffTool
            .call(json!({
                "file_path": "notes.txt",
                "proposed_content": "just some prose, not a scanned language"
            }))
            .await
            .unwrap();
        assert_eq!(out["scanned"], json!(false));
        assert_eq!(out["detected_language"], serde_json::Value::Null);
        assert_eq!(out["findings"], json!([]));
        assert!(
            out["reason"].as_str().unwrap().contains("does not scan"),
            "expected an explicit reason, got: {out}"
        );
    }

    #[tokio::test]
    async fn extensionless_path_is_reported_as_unsupported() {
        let out = InspectDiffTool
            .call(json!({ "file_path": "Makefile", "proposed_content": "all:\n\techo hi" }))
            .await
            .unwrap();
        assert_eq!(out["scanned"], json!(false));
    }

    #[tokio::test]
    async fn supported_language_scans_and_echoes_detected_language() {
        let out = InspectDiffTool
            .call(json!({
                "file_path": "mod.py",
                "proposed_content": "x = 1\n"
            }))
            .await
            .unwrap();
        assert_eq!(out["scanned"], json!(true));
        assert_eq!(out["detected_language"], json!("python"));
        assert!(out["findings"].is_array());
        assert_eq!(out["autofixable_count"], json!(0));
    }

    #[tokio::test]
    async fn python_in_memory_scan_uses_logical_filename_and_autofixes_ast() {
        let src = r#"from openai import OpenAI

client = OpenAI()

def run(user_msg: str):
    return client.chat.completions.create(
        model="gpt-4-turbo-preview",
        n=3,
        max_completion_tokens=256,
        messages=[{"role": "user", "content": user_msg}],
    )
"#;

        // 1. Scan-only mode uses exact caller path (never /tmp/...) and reports autofixable_count.
        let scan = InspectDiffTool
            .call(json!({
                "file_path": "src/agents/runner.py",
                "experimental": true,
                "proposed_content": src
            }))
            .await
            .unwrap();
        assert_eq!(scan["scanned"], json!(true));
        assert_eq!(scan["detected_language"], json!("python"));
        let findings = scan["findings"].as_array().unwrap();
        assert!(!findings.is_empty(), "expected findings for n=3 / gpt-4o");
        for f in findings {
            assert_eq!(
                f["file"],
                json!("src/agents/runner.py"),
                "finding.file must use logical filename, never a temp path"
            );
        }
        assert!(
            scan["autofixable_count"].as_u64().unwrap() >= 2,
            "expected >= 2 autofixable findings, got {scan}"
        );
        assert!(scan.get("fixed_content").is_none());

        // 2. Autofix mode returns repaired Python source, unified diff, applied_edits, and fewer remaining findings.
        let fixed = InspectDiffTool
            .call(json!({
                "file_path": "src/agents/runner.py",
                "experimental": true,
                "proposed_content": src,
                "autofix": true
            }))
            .await
            .unwrap();
        assert_eq!(fixed["rolled_back_on_syntax_error"], json!(false));
        let applied = fixed["applied_edits"].as_array().unwrap();
        assert!(!applied.is_empty(), "expected applied edits: {fixed}");
        let fixed_content = fixed["fixed_content"].as_str().unwrap();
        assert!(
            fixed_content.contains("n=1"),
            "n=3 must be autofixed to n=1:\n{fixed_content}"
        );
        assert!(
            !fixed_content.contains("\"gpt-4-turbo-preview\""),
            "deprecated gpt-4-turbo-preview must be autofixed:\n{fixed_content}"
        );
        let diff = fixed["unified_diff"].as_str().unwrap();
        assert!(
            diff.contains("--- a/src/agents/runner.py")
                && diff.contains("+++ b/src/agents/runner.py"),
            "unified_diff must reference logical filename:\n{diff}"
        );
        let remaining = fixed["remaining_findings"].as_array().unwrap();
        assert!(
            remaining.len() < findings.len(),
            "remaining_findings ({}) must be fewer than initial ({})",
            remaining.len(),
            findings.len()
        );
        for f in remaining {
            assert_eq!(f["file"], json!("src/agents/runner.py"));
        }
    }

    #[tokio::test]
    async fn typescript_in_memory_scan_and_autofix_repairs_llm_call() {
        let src = r#"import OpenAI from "openai";

const client = new OpenAI();

export async function summarize(text: string) {
  return client.responses.create({
    model: "gpt-5.4",
    store: true,
    max_output_tokens: 512,
    input: text,
  });
}
"#;

        let out = InspectDiffTool
            .call(json!({
                "file_path": "web/src/llm/summarize.ts",
                "experimental": true,
                "proposed_content": src,
                "autofix": true
            }))
            .await
            .unwrap();
        assert_eq!(out["scanned"], json!(true));
        assert_eq!(out["detected_language"], json!("typescript"));
        assert_eq!(out["rolled_back_on_syntax_error"], json!(false));

        let findings = out["findings"].as_array().unwrap();
        assert!(
            findings
                .iter()
                .any(|f| f["rule_id"] == "openai-responses-store-default-true"),
            "expected store-default finding: {findings:?}"
        );
        for f in findings {
            assert_eq!(f["file"], json!("web/src/llm/summarize.ts"));
        }

        let fixed_content = out["fixed_content"].as_str().unwrap();
        assert!(
            fixed_content.contains("store: false"),
            "store: true must be patched to store: false:\n{fixed_content}"
        );
        let applied = out["applied_edits"].as_array().unwrap();
        assert!(
            applied
                .iter()
                .any(|e| e["rule_id"] == "openai-responses-store-default-true"),
            "expected applied edit for store-default: {applied:?}"
        );
        let diff = out["unified_diff"].as_str().unwrap();
        assert!(diff.contains("-    store: true,"), "diff =\n{diff}");
        assert!(diff.contains("+    store: false,"), "diff =\n{diff}");

        let remaining = out["remaining_findings"].as_array().unwrap();
        assert!(
            !remaining
                .iter()
                .any(|f| f["rule_id"] == "openai-responses-store-default-true"),
            "fixed rule must be gone from remaining_findings: {remaining:?}"
        );
    }

    #[tokio::test]
    async fn honors_python_and_typescript_tt_inspect_ignore_directives() {
        let py_unignored = r#"from openai import OpenAI

client = OpenAI()

def run(user_msg: str):
    return client.chat.completions.create(
        model="gpt-4-turbo-preview",
        n=3,
        max_completion_tokens=256,
        messages=[{"role": "user", "content": user_msg}],
    )
"#;
        let py_base = InspectDiffTool
            .call(json!({
                "file_path": "src/ignored.py",
                "experimental": true,
                "proposed_content": py_unignored
            }))
            .await
            .unwrap();
        let py_base_rules: Vec<&str> = py_base["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["rule_id"].as_str().unwrap())
            .collect();
        assert!(py_base_rules.contains(&"model-deprecated"));
        assert!(py_base_rules.contains(&"output-n-greater-than-one"));

        // Previous-line rule-specific ignore suppresses ONLY model-deprecated while
        // inline ignore suppresses output-n-greater-than-one on the call line.
        let py_partial = r#"from openai import OpenAI

client = OpenAI()

def run(user_msg: str):
    # tt-inspect-ignore: model-deprecated
    return client.chat.completions.create(
        model="gpt-4-turbo-preview",
        n=3,
        max_completion_tokens=256,
        messages=[{"role": "user", "content": user_msg}],
    )
"#;

        let py_partial_out = InspectDiffTool
            .call(json!({
                "file_path": "src/ignored.py",
                "experimental": true,
                "proposed_content": py_partial
            }))
            .await
            .unwrap();
        let py_partial_rules: Vec<&str> = py_partial_out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["rule_id"].as_str().unwrap())
            .collect();
        assert!(
            !py_partial_rules.contains(&"model-deprecated"),
            "previous-line # tt-inspect-ignore: model-deprecated must suppress finding, got {py_partial_rules:?}"
        );
        assert!(
            py_partial_rules.contains(&"output-n-greater-than-one"),
            "rule-scoped ignore must NOT suppress unrelated rules, got {py_partial_rules:?}"
        );

        let py_both = r#"from openai import OpenAI

client = OpenAI()

def run(user_msg: str):
    # tt-inspect-ignore: model-deprecated
    return client.chat.completions.create(  # tt-inspect-ignore: output-n-greater-than-one
        model="gpt-4-turbo-preview",
        n=3,
        max_completion_tokens=256,
        messages=[{"role": "user", "content": user_msg}],
    )
"#;

        let py_both_out = InspectDiffTool
            .call(json!({
                "file_path": "src/ignored.py",
                "experimental": true,
                "proposed_content": py_both
            }))
            .await
            .unwrap();
        let py_both_rules: Vec<&str> = py_both_out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["rule_id"].as_str().unwrap())
            .collect();
        assert!(
            !py_both_rules.contains(&"model-deprecated")
                && !py_both_rules.contains(&"output-n-greater-than-one"),
            "previous-line + inline # tt-inspect-ignore must suppress both rules, got {py_both_rules:?}"
        );

        let ts_unignored = r#"import OpenAI from "openai";

const client = new OpenAI();

export async function summarize(text: string) {
  return client.responses.create({
    model: "gpt-5.4",
    store: true,
    max_output_tokens: 512,
    input: text,
  });
}
"#;
        let ts_base = InspectDiffTool
            .call(json!({
                "file_path": "web/src/ignored.ts",
                "experimental": true,
                "proposed_content": ts_unignored
            }))
            .await
            .unwrap();
        assert!(ts_base["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["rule_id"] == "openai-responses-store-default-true"));

        let ts_src = r#"import OpenAI from "openai";

const client = new OpenAI();

export async function summarize(text: string) {
  // tt-inspect-ignore: openai-responses-store-default-true
  return client.responses.create({
    model: "gpt-5.4",
    store: true,
    max_output_tokens: 512,
    input: text,
  });
}
"#;
        let ts_out = InspectDiffTool
            .call(json!({
                "file_path": "web/src/ignored.ts",
                "experimental": true,
                "proposed_content": ts_src
            }))
            .await
            .unwrap();
        let ts_rules: Vec<&str> = ts_out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["rule_id"].as_str().unwrap())
            .collect();
        assert!(
            !ts_rules.contains(&"openai-responses-store-default-true"),
            "// tt-inspect-ignore must suppress finding, got {ts_rules:?}"
        );
    }

    #[tokio::test]
    async fn changed_only_scopes_findings_and_autofixes_to_newly_added_lines() {
        let original = r#"from openai import OpenAI

client = OpenAI()

def legacy_handler(user_msg: str):
    return client.chat.completions.create(
        model="gpt-4-turbo-preview",
        n=3,
        max_completion_tokens=256,
        messages=[{"role": "user", "content": user_msg}],
    )
"#;

        let proposed = r#"from openai import OpenAI

client = OpenAI()

def legacy_handler(user_msg: str):
    return client.chat.completions.create(
        model="gpt-4-turbo-preview",
        n=3,
        max_completion_tokens=256,
        messages=[{"role": "user", "content": user_msg}],
    )

def new_handler(user_msg: str):
    return client.chat.completions.create(
        model="gpt-4-turbo-preview",
        n=4,
        max_completion_tokens=256,
        messages=[{"role": "user", "content": user_msg}],
    )
"#;

        // 1. Scan-only with changed_only: true suppresses legacy_handler findings.
        let scan = InspectDiffTool
            .call(json!({
                "file_path": "src/handlers.py",
                "experimental": true,
                "original_content": original,
                "proposed_content": proposed,
                "changed_only": true
            }))
            .await
            .unwrap();
        assert_eq!(scan["changed_lines_scoped"], json!(true));
        let suppressed = scan["suppressed_unchanged_count"].as_u64().unwrap();
        assert!(
            suppressed >= 2,
            "expected pre-existing legacy_handler findings to be suppressed, got {scan}"
        );
        let findings = scan["findings"].as_array().unwrap();
        assert!(
            !findings.is_empty(),
            "expected findings on newly added new_handler lines"
        );
        for f in findings {
            assert!(
                f["line"].as_u64().unwrap() >= 13,
                "scoped finding must belong to added lines (>= 13), got {f}"
            );
        }

        // 2. Autofix with changed_only: true repairs ONLY new_handler and leaves legacy_handler untouched.
        let fixed = InspectDiffTool
            .call(json!({
                "file_path": "src/handlers.py",
                "experimental": true,
                "original_content": original,
                "proposed_content": proposed,
                "changed_only": true,
                "autofix": true
            }))
            .await
            .unwrap();
        assert_eq!(fixed["changed_lines_scoped"], json!(true));
        assert!(fixed["suppressed_unchanged_count"].as_u64().unwrap() >= 2);
        let fixed_content = fixed["fixed_content"].as_str().unwrap();

        let (legacy_part, new_part) = fixed_content
            .split_once("def new_handler")
            .expect("both handlers remain present");
        assert!(
            legacy_part.contains("model=\"gpt-4-turbo-preview\"") && legacy_part.contains("n=3"),
            "untouched legacy_handler must not be modified:\n{legacy_part}"
        );
        assert!(
            !new_part.contains("model=\"gpt-4-turbo-preview\"") && new_part.contains("n=1"),
            "newly added new_handler must be autofixed:\n{new_part}"
        );

        // Remaining findings stay scoped (no pre-existing legacy_handler lines leaked back).
        for f in fixed["remaining_findings"].as_array().unwrap() {
            assert!(
                f["line"].as_u64().unwrap() >= 13,
                "remaining_findings must remain scoped to changed lines, got {f}"
            );
        }
    }

    #[tokio::test]
    async fn default_max_tokens_opts_in_to_output_no_max_tokens_autofix() {
        let src = r#"from openai import OpenAI

client = OpenAI()

def ask(msg: str):
    return client.chat.completions.create(
        model="gpt-5.4",
        messages=[{"role": "user", "content": msg}],
    )
"#;

        // Without default_max_tokens: output-no-max-tokens is NOT autofixed.
        let without_opt = InspectDiffTool
            .call(json!({
                "file_path": "src/ask.py",
                "experimental": true,
                "proposed_content": src,
                "autofix": true
            }))
            .await
            .unwrap();
        assert!(
            !without_opt["applied_edits"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["rule_id"] == "output-no-max-tokens"),
            "output-no-max-tokens must stay opt-in when default_max_tokens is omitted"
        );
        assert!(
            !without_opt["fixed_content"]
                .as_str()
                .unwrap()
                .contains("max_completion_tokens="),
            "should not insert max_completion_tokens without opt-in"
        );

        // With default_max_tokens: 1024 + autofix: true, output-no-max-tokens IS autofixed!
        let with_opt = InspectDiffTool
            .call(json!({
                "file_path": "src/ask.py",
                "experimental": true,
                "proposed_content": src,
                "autofix": true,
                "default_max_tokens": 1024
            }))
            .await
            .unwrap();
        assert_eq!(with_opt["rolled_back_on_syntax_error"], json!(false));
        assert!(
            with_opt["applied_edits"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["rule_id"] == "output-no-max-tokens"),
            "expected applied edit for output-no-max-tokens: {with_opt}"
        );
        let fixed_content = with_opt["fixed_content"].as_str().unwrap();
        assert!(
            fixed_content.contains("max_completion_tokens=1024"),
            "expected max_completion_tokens=1024 in fixed_content:\n{fixed_content}"
        );
        assert!(
            !with_opt["remaining_findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["rule_id"] == "output-no-max-tokens"),
            "output-no-max-tokens must be resolved in remaining_findings: {with_opt}"
        );

        // Invalid default_max_tokens (0 or > 200_000) must be rejected cleanly.
        assert!(InspectDiffTool
            .call(json!({
                "file_path": "src/ask.py",
                "experimental": true,
                "proposed_content": src,
                "default_max_tokens": 0
            }))
            .await
            .is_err());
        assert!(InspectDiffTool
            .call(json!({
                "file_path": "src/ask.py",
                "experimental": true,
                "proposed_content": src,
                "default_max_tokens": 250_000
            }))
            .await
            .is_err());
    }

    #[test]
    fn compute_changed_line_ranges_handles_hunks_deletions_and_huge_fallback() {
        assert_eq!(
            compute_changed_line_ranges("a\nb\nc\n", "a\nb\nc\n"),
            vec![]
        );
        assert_eq!(
            compute_changed_line_ranges("a\nOLD1\nmid\nOLD2\nz\n", "a\nNEW1\nmid\nNEW2\nz\n"),
            vec![(2, 2), (4, 4)]
        );
        // Pure deletion produces no changed lines in proposed.
        assert_eq!(compute_changed_line_ranges("a\nb\nc\n", "a\nc\n"), vec![]);
        // Pure insertion into empty file marks all proposed lines.
        assert_eq!(compute_changed_line_ranges("", "x\ny\n"), vec![(1, 2)]);
        // Huge >5,000-line file with distant changes falls back safely without OOM.
        let orig_lines: Vec<String> = (1..=5_200).map(|i| format!("line_{i}")).collect();
        let mut prop_lines = orig_lines.clone();
        prop_lines[1] = "changed_top".to_string();
        prop_lines[5_198] = "changed_bottom".to_string();
        let orig = orig_lines.join("\n");
        let prop = prop_lines.join("\n");
        let ranges = compute_changed_line_ranges(&orig, &prop);
        assert_eq!(ranges, vec![(2, 5_199)]);
    }

    #[test]
    fn sanitize_ext_keeps_simple_extensions() {
        assert_eq!(sanitize_ext("rs"), "rs");
        assert_eq!(sanitize_ext("py"), "py");
        assert_eq!(sanitize_ext("md"), "md");
    }

    #[test]
    fn sanitize_ext_strips_non_alnum_and_caps_length() {
        // Path/suffix-injection characters are dropped.
        assert_eq!(sanitize_ext("rs/../../etc"), "rsetc");
        assert_eq!(sanitize_ext("sh; rm -rf"), "shrmrf");
        // Capped at 16 chars.
        assert_eq!(sanitize_ext(&"a".repeat(50)).len(), 16);
        // Empty / all-junk extensions collapse to empty (no suffix).
        assert_eq!(sanitize_ext(""), "");
        assert_eq!(sanitize_ext("!@#$"), "");
    }

    #[tokio::test]
    async fn only_rules_exclude_rules_and_rule_summaries_work_end_to_end() {
        let src = r#"from openai import OpenAI

client = OpenAI()

def run(user_msg: str):
    return client.chat.completions.create(
        model="gpt-4-turbo-preview",
        n=3,
        max_completion_tokens=256,
        messages=[{"role": "user", "content": user_msg}],
    )
"#;

        // 1. only_rules restricts scan, autofix, rescan, and rule_summaries strictly to selected rules.
        let only_out = InspectDiffTool
            .call(json!({
                "file_path": "src/agents/runner.py",
                "experimental": true,
                "proposed_content": src,
                "only_rules": ["output-n-greater-than-one"],
                "autofix": true
            }))
            .await
            .unwrap();
        let only_findings = only_out["findings"].as_array().unwrap();
        assert_eq!(only_findings.len(), 1);
        assert_eq!(
            only_findings[0]["rule_id"],
            json!("output-n-greater-than-one")
        );
        assert!(only_out["fixed_content"].as_str().unwrap().contains("n=1"));
        assert!(
            only_out["fixed_content"]
                .as_str()
                .unwrap()
                .contains("\"gpt-4-turbo-preview\""),
            "unselected model-deprecated rule must not be patched"
        );
        assert!(
            only_out["remaining_findings"]
                .as_array()
                .unwrap()
                .is_empty(),
            "post-autofix rescan must honor only_rules: {only_out}"
        );
        let summaries = only_out["rule_summaries"].as_object().unwrap();
        assert_eq!(summaries.len(), 1);
        let n_summary = summaries
            .get("output-n-greater-than-one")
            .expect("rule_summaries must contain finding rule_id");
        assert!(n_summary["title"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(n_summary["why_it_costs_money"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));
        assert!(n_summary["how_to_fix"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));
        assert_eq!(n_summary["autofixable"], json!(true));

        // 2. exclude_rules omits excluded rules from scan, autofix, and rule_summaries.
        let excl_out = InspectDiffTool
            .call(json!({
                "file_path": "src/agents/runner.py",
                "experimental": true,
                "proposed_content": src,
                "exclude_rules": ["model-deprecated"]
            }))
            .await
            .unwrap();
        let excl_ids: Vec<&str> = excl_out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["rule_id"].as_str().unwrap())
            .collect();
        assert!(!excl_ids.contains(&"model-deprecated"));
        assert!(excl_ids.contains(&"output-n-greater-than-one"));
        let excl_summaries = excl_out["rule_summaries"].as_object().unwrap();
        assert!(!excl_summaries.contains_key("model-deprecated"));
        assert!(excl_summaries.contains_key("output-n-greater-than-one"));

        // 3. Unknown rule ID returns InvalidParams with typo suggestion.
        let bad_err = InspectDiffTool
            .call(json!({
                "file_path": "src/agents/runner.py",
                "experimental": true,
                "proposed_content": src,
                "only_rules": ["model-deprected"]
            }))
            .await
            .unwrap_err();
        assert!(
            bad_err
                .to_string()
                .contains("did you mean 'model-deprecated'?"),
            "expected suggestion in error: {bad_err}"
        );

        // 4. Empty effective rule set (only cancelled by exclude) fails closed.
        let empty_err = InspectDiffTool
            .call(json!({
                "file_path": "src/agents/runner.py",
                "experimental": true,
                "proposed_content": src,
                "only_rules": ["model-deprecated"],
                "exclude_rules": ["model-deprecated"]
            }))
            .await
            .unwrap_err();
        assert!(empty_err.to_string().contains("0 active rules"));
    }
}
