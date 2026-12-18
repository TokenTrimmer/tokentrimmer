//! `inspect_diff` — in-memory TokenTrimmer Inspect static analysis + optional
//! deterministic AST-verified autofix on proposed file contents.
//!
//! Runs directly against `tt_inspect_rules_tier1::all_rules()` in memory using
//! the caller's logical `file_path` — never creating temp files or leaking
//! `/tmp/...` paths into findings.

use std::collections::HashSet;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tt_inspect_cli::fix::{fix_source, SUPPORTED_AUTOFIX_RULES};
use tt_inspect_core::{Finding, Language};

use crate::error::McpError;
use crate::protocol::ToolDef;
use crate::tools::Tool;

pub struct InspectDiffTool;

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

/// Run all Tier-1 rules in memory against `source` using the caller's logical
/// `logical_path` (no temp files written to disk). Results are deduplicated
/// and deterministically sorted by `(file, line, rule_id)`.
fn scan_source_in_memory(source: &str, lang: Language, logical_path: &str) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mut seen: HashSet<(String, u32, String)> = HashSet::new();
    for rule in tt_inspect_rules_tier1::all_rules() {
        if !rule.supported_languages().contains(&lang) {
            continue;
        }
        for f in rule.check(source, lang, logical_path) {
            if seen.insert((f.file.clone(), f.line, f.rule_id.clone())) {
                findings.push(f);
            }
        }
    }
    findings.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.rule_id.cmp(&b.rule_id))
    });
    findings
}

fn count_autofixable(findings: &[Finding], lang: Language) -> usize {
    if !matches!(
        lang,
        Language::Python | Language::Typescript | Language::Javascript
    ) {
        return 0;
    }
    findings
        .iter()
        .filter(|f| SUPPORTED_AUTOFIX_RULES.contains(&f.rule_id.as_str()))
        .count()
}

#[derive(Deserialize)]
struct Input {
    file_path: String,
    proposed_content: String,
    #[serde(default)]
    autofix: Option<bool>,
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
                content before writing. Returns findings (severity, rule_id, line, message, \
                fix_hint) using the caller's logical file_path. Set `autofix: true` to compute \
                AST-verified deterministic patches (`fixed_content`, `unified_diff`, \
                `applied_edits`, `remaining_findings`). 100% offline — no temp files or API key required.",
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
                    "autofix": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, apply deterministic AST-verified autofixes in memory and return fixed_content, unified_diff, applied_edits, and remaining_findings."
                    }
                },
                "required": ["file_path", "proposed_content"]
            }),
        }
    }

    async fn call(&self, params: Value) -> Result<Value, McpError> {
        let inp: Input =
            serde_json::from_value(params).map_err(|e| McpError::InvalidParams(e.to_string()))?;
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

        let findings = scan_source_in_memory(&inp.proposed_content, lang, &inp.file_path);
        let autofixable_count = count_autofixable(&findings, lang);

        if inp.autofix.unwrap_or(false) {
            let outcome = fix_source(&inp.proposed_content, lang, &inp.file_path, &findings);
            let remaining_findings =
                if !outcome.applied_edits.is_empty() && outcome.fixed != inp.proposed_content {
                    scan_source_in_memory(&outcome.fixed, lang, &inp.file_path)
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

            return Ok(json!({
                "findings": findings,
                "scanned": true,
                "detected_language": lang,
                "autofixable_count": autofixable_count,
                "fixed_content": outcome.fixed,
                "unified_diff": outcome.diff,
                "applied_edits": applied_edits,
                "remaining_findings": remaining_findings,
                "skipped_manual": skipped_manual,
                "rolled_back_on_syntax_error": outcome.rolled_back_on_syntax_error,
            }));
        }

        Ok(json!({
            "findings": findings,
            "scanned": true,
            "detected_language": lang,
            "autofixable_count": autofixable_count,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{sanitize_ext, InspectDiffTool};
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
}
