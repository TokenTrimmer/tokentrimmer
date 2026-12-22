//! Reusable plain-English rule listing, `--explain` terminal cards, and
//! actionable `stderr` tip footers shared by `tt-inspect` and `tt inspect`.

use std::fmt::Write as _;

use serde::Serialize;
use tt_inspect_core::output::is_rule_autofixable;
use tt_inspect_core::{Finding, Severity};
use tt_inspect_rules_tier1::catalog::{
    is_default_rule, lookup_rule, rule_catalog, suggest_similar_rule, RuleMetadata, RULE_CATEGORIES,
};

const RULE_OUTPUT_NO_MAX_TOKENS: &str = "output-no-max-tokens";

/// Output format supported by `--list-rules`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListRulesFormat {
    Table,
    Markdown,
    Json,
}

impl ListRulesFormat {
    /// Parse `--format` for `--list-rules`, optionally inferring from an
    /// `--output` file extension when `--format` is omitted.
    pub fn resolve(explicit: Option<&str>, output: Option<&str>) -> anyhow::Result<Self> {
        match explicit {
            Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "table" | "text" => Ok(Self::Table),
                "md" | "markdown" => Ok(Self::Markdown),
                "json" => Ok(Self::Json),
                other => anyhow::bail!(
                    "unknown --format '{other}' for --list-rules (expected: table, markdown, json)"
                ),
            },
            None => match output {
                Some(p) if p.ends_with(".json") => Ok(Self::Json),
                Some(p) if p.ends_with(".md") || p.ends_with(".markdown") => Ok(Self::Markdown),
                _ => Ok(Self::Table),
            },
        }
    }
}

fn normalize_category_key(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|ch| if ch == '-' || ch == '_' { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Resolve a user-supplied category string to its canonical display name in
/// [`RULE_CATEGORIES`]. Accepts case-insensitive matches as well as hyphenated
/// or underscored spellings (e.g. `"prompt-cache"`, `"agent_loops"`).
pub fn resolve_category(raw: &str) -> Result<&'static str, String> {
    let key = normalize_category_key(raw);
    if key.is_empty() {
        return Err(format!(
            "category must not be blank (valid categories: {})",
            RULE_CATEGORIES.join(", ")
        ));
    }
    for &cat in RULE_CATEGORIES {
        if normalize_category_key(cat) == key {
            return Ok(cat);
        }
    }
    Err(format!(
        "unknown category '{}'; expected one of: {}",
        raw.trim(),
        RULE_CATEGORIES.join(", ")
    ))
}

/// Filter [`rule_catalog()`] by optional category and `autofix_only` flag.
pub fn filter_catalog(
    category: Option<&str>,
    autofix_only: bool,
) -> Result<Vec<&'static RuleMetadata>, String> {
    let canonical_cat = category.map(resolve_category).transpose()?;
    let matched = rule_catalog()
        .iter()
        .filter(|meta| canonical_cat.is_none_or(|c| meta.category == c))
        .filter(|meta| !autofix_only || meta.autofixable)
        .collect();
    Ok(matched)
}

fn severity_label(sev: Severity) -> &'static str {
    match sev {
        Severity::Critical => "critical",
        Severity::High => "high",
        Severity::Medium => "medium",
        Severity::Low => "low",
    }
}

fn autofix_short_label(meta: &RuleMetadata) -> &'static str {
    if meta.autofixable {
        "yes"
    } else if meta.autofix_note.is_some() {
        "opt-in"
    } else {
        "no"
    }
}

fn runs_label(meta: &RuleMetadata) -> &'static str {
    if is_default_rule(meta.id) {
        "default"
    } else {
        "experimental"
    }
}

#[derive(Serialize)]
struct JsonRuleEntry<'a> {
    #[serde(flatten)]
    metadata: &'a RuleMetadata,
    runs_by_default: bool,
    docs_url: String,
    cli_command: String,
}

fn defaults_first<'a>(rules: &[&'a RuleMetadata]) -> Vec<&'a RuleMetadata> {
    let (mut first, rest): (Vec<_>, Vec<_>) =
        rules.iter().copied().partition(|m| is_default_rule(m.id));
    first.extend(rest);
    first
}

/// Render a list of rules for `--list-rules` in `table`, `markdown`, or `json`
/// format.
#[must_use]
pub fn format_rule_list(rules: &[&RuleMetadata], format: ListRulesFormat) -> String {
    match format {
        ListRulesFormat::Json => {
            let entries: Vec<JsonRuleEntry<'_>> = rules
                .iter()
                .map(|meta| JsonRuleEntry {
                    metadata: meta,
                    runs_by_default: is_default_rule(meta.id),
                    docs_url: meta.docs_url(),
                    cli_command: meta.cli_command(),
                })
                .collect();
            let mut json =
                serde_json::to_string_pretty(&entries).unwrap_or_else(|_| "[]".to_string());
            json.push('\n');
            json
        }
        ListRulesFormat::Markdown => {
            let autofix_count = rules.iter().filter(|m| m.autofixable).count();
            let default_count = rules.iter().filter(|m| is_default_rule(m.id)).count();
            let mut out = String::new();
            let _ = writeln!(
                out,
                "**{}** rule(s): {default_count} run by default, the rest with `--experimental` ({autofix_count} auto-fixable)\n",
                rules.len()
            );
            out.push_str("| Rule ID | Runs | Severity | Auto-fix | Category | Title |\n");
            out.push_str("|---|---|---|---|---|---|\n");
            for meta in defaults_first(rules) {
                let sev = severity_label(meta.severity);
                let fix = autofix_short_label(meta);
                let _ = writeln!(
                    out,
                    "| `{}` | {} | {} | {} | {} | {} |",
                    meta.id,
                    runs_label(meta),
                    sev,
                    fix,
                    meta.category,
                    meta.title
                );
            }
            out
        }
        ListRulesFormat::Table => {
            let autofix_count = rules.iter().filter(|m| m.autofixable).count();
            let id_w = rules
                .iter()
                .map(|m| m.id.len())
                .max()
                .unwrap_or(7)
                .max("RULE ID".len());
            let default_count = rules.iter().filter(|m| is_default_rule(m.id)).count();
            let runs_w = "experimental".len();
            let sev_w = "SEVERITY".len();
            let fix_w = "AUTOFIX".len();
            let cat_w = rules
                .iter()
                .map(|m| m.category.len())
                .max()
                .unwrap_or(8)
                .max("CATEGORY".len());

            let mut out = String::new();
            let _ = writeln!(
                out,
                "TokenTrimmer Inspect Rules ({} rule(s) | {default_count} run by default | {autofix_count} auto-fixable)\n",
                rules.len()
            );
            let _ = writeln!(
                out,
                "{:<id_w$}  {:<runs_w$}  {:<sev_w$}  {:<fix_w$}  {:<cat_w$}  TITLE",
                "RULE ID", "RUNS", "SEVERITY", "AUTOFIX", "CATEGORY"
            );
            let _ = writeln!(
                out,
                "{}  {}  {}  {}  {}  {}",
                "-".repeat(id_w),
                "-".repeat(runs_w),
                "-".repeat(sev_w),
                "-".repeat(fix_w),
                "-".repeat(cat_w),
                "-".repeat(32)
            );
            for meta in defaults_first(rules) {
                let _ = writeln!(
                    out,
                    "{:<id_w$}  {:<runs_w$}  {:<sev_w$}  {:<fix_w$}  {:<cat_w$}  {}",
                    meta.id,
                    runs_label(meta),
                    severity_label(meta.severity),
                    autofix_short_label(meta),
                    meta.category,
                    meta.title
                );
            }
            out.push_str(
                "\nRun every rule with `tt-inspect . --experimental`, or one with `--only <rule-id>`.\nTip: run `tt-inspect --explain <rule-id>` for plain-English cost impact and fix details.\n",
            );
            out
        }
    }
}

/// Render a plain-English terminal card for `--explain <RULE_ID>`.
///
/// Fails closed with a `"did you mean '<id>'?"` suggestion when `rule_id` is
/// unknown.
pub fn format_rule_explanation(rule_id: &str) -> Result<String, String> {
    let trimmed = rule_id.trim();
    let Some(meta) = lookup_rule(trimmed) else {
        if let Some(suggestion) = suggest_similar_rule(trimmed) {
            return Err(format!(
                "unknown rule ID '{trimmed}'; did you mean '{suggestion}'? Run `tt-inspect --list-rules` to see all available rules."
            ));
        }
        return Err(format!(
            "unknown rule ID '{trimmed}'. Run `tt-inspect --list-rules` to see all available rules."
        ));
    };

    let autofix_status = if meta.autofixable {
        "Yes (deterministic AST edit via --fix)".to_string()
    } else if let Some(note) = meta.autofix_note {
        format!("Opt-in ({note})")
    } else {
        "No (manual fix required)".to_string()
    };

    let mut out = String::new();
    let _ = writeln!(out, "{}", meta.title);
    let _ = writeln!(out, "{}", "=".repeat(meta.title.len()));
    let _ = writeln!(out, "Rule ID:      {}", meta.id);
    let _ = writeln!(out, "Category:     {}", meta.category);
    let _ = writeln!(out, "Severity:     {}", severity_label(meta.severity));
    let _ = writeln!(
        out,
        "Runs:         {}",
        if is_default_rule(meta.id) {
            "by default"
        } else {
            "only when named with --only, or with --experimental"
        }
    );
    let _ = writeln!(out, "Auto-fixable: {autofix_status}");
    let _ = writeln!(out, "Languages:    {}", meta.languages.join(", "));
    out.push('\n');
    let _ = writeln!(out, "What it catches:\n  {}\n", meta.what_it_catches);
    let _ = writeln!(out, "Why it costs money:\n  {}\n", meta.why_it_costs_money);
    let _ = writeln!(out, "How to fix:\n  {}\n", meta.how_to_fix);
    let _ = writeln!(out, "Try it:  {}", meta.cli_command());
    let _ = writeln!(out, "Docs:    {}", meta.docs_url());
    Ok(out)
}

/// Render actionable plain-English tips intended for `stderr` ONLY (never
/// `stdout`, so machine-readable JSON/SARIF/HTML/Markdown/SVG output stays
/// completely unchanged).
///
/// Returns an empty string when `fix_applied` is `true` or `findings` is empty.
#[must_use]
pub fn format_actionable_tips(findings: &[Finding], fix_applied: bool) -> String {
    if fix_applied || findings.is_empty() {
        return String::new();
    }

    let total = findings.len();
    let autofixable = findings
        .iter()
        .filter(|f| is_rule_autofixable(&f.rule_id))
        .count();
    let has_no_max_tokens = findings
        .iter()
        .any(|f| f.rule_id == RULE_OUTPUT_NO_MAX_TOKENS);
    let first_rule_id = findings[0].rule_id.as_str();

    let mut out = String::new();
    if autofixable > 0 {
        let _ = writeln!(
            out,
            "Tip: {autofixable} of {total} finding(s) can be safely auto-fixed with AST edits. Preview: tt-inspect . --fix-dry-run (apply: --fix)"
        );
    }
    if has_no_max_tokens {
        out.push_str(
            "Tip: to also auto-fix output-no-max-tokens, pass --default-max-tokens 4096 (e.g. tt-inspect . --fix-dry-run --default-max-tokens 4096).\n",
        );
    }
    let _ = writeln!(
        out,
        "Tip: run `tt-inspect --explain {first_rule_id}` for plain-English cost impact and fix details."
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_finding(rule_id: &str, severity: Severity) -> Finding {
        Finding {
            rule_id: rule_id.to_string(),
            severity,
            file: "src/app.py".to_string(),
            line: 10,
            message: "sample finding".to_string(),
            confidence: 0.9,
            fix_hint: None,
        }
    }

    #[test]
    fn filter_catalog_handles_categories_case_insensitively_and_autofix_only() {
        let all = filter_catalog(None, false).unwrap();
        assert_eq!(all.len(), 45);

        let autofix = filter_catalog(None, true).unwrap();
        assert_eq!(autofix.len(), 25);
        assert!(autofix.iter().all(|m| m.autofixable));

        let cache = filter_catalog(Some("prompt-cache"), false).unwrap();
        assert!(!cache.is_empty());
        assert!(cache.iter().all(|m| m.category == "Prompt Cache"));

        let loops_auto = filter_catalog(Some("Agent Loops"), true).unwrap();
        assert_eq!(loops_auto.len(), 3);
        assert!(loops_auto
            .iter()
            .all(|m| m.category == "Agent Loops" && m.autofixable));

        let err = filter_catalog(Some("not-a-category"), false).unwrap_err();
        assert!(err.contains("Prompt Cache"));
    }

    #[test]
    fn format_rule_list_renders_table_markdown_and_json() {
        let rules = filter_catalog(Some("Output Limits"), false).unwrap();

        let table = format_rule_list(&rules, ListRulesFormat::Table);
        assert!(table.contains("RULE ID"));
        assert!(table.contains("output-no-max-tokens"));
        assert!(table.contains("opt-in"));

        let md = format_rule_list(&rules, ListRulesFormat::Markdown);
        assert!(md.contains("| Rule ID | Runs |"), "{md}");
        assert!(md.contains("`output-no-max-tokens`"));

        let json_str = format_rule_list(&rules, ListRulesFormat::Json);
        let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), rules.len());
        assert!(arr.iter().any(|item| {
            item["id"] == "output-no-max-tokens"
                && item["autofixable"] == false
                && item["docs_url"] == "https://tokentrimmer.com/inspect/output-no-max-tokens"
        }));
    }

    #[test]
    fn format_rule_explanation_renders_card_and_suggests_on_typo() {
        let card = format_rule_explanation("cache-anthropic-ttl-order-invalid").unwrap();
        assert!(card.contains("Anthropic Cache TTL Order Invalid"));
        assert!(card.contains("Rule ID:      cache-anthropic-ttl-order-invalid"));
        assert!(card.contains("Category:     Prompt Cache"));
        assert!(card.contains("Severity:     critical"));
        assert!(card.contains("What it catches:"));
        assert!(card.contains("Why it costs money:"));
        assert!(card.contains("How to fix:"));
        assert!(
            card.contains("tt-inspect . --only cache-anthropic-ttl-order-invalid --fix-dry-run")
        );
        assert!(card.contains("https://tokentrimmer.com/inspect/cache-anthropic-ttl-order-invalid"));

        let err = format_rule_explanation("model-deprected").unwrap_err();
        assert!(err.contains("did you mean 'model-deprecated'?"));
    }

    #[test]
    fn format_actionable_tips_respects_fix_applied_and_rule_kinds() {
        assert_eq!(format_actionable_tips(&[], false), "");

        let findings = vec![
            sample_finding("model-deprecated", Severity::Medium),
            sample_finding("output-no-max-tokens", Severity::High),
        ];
        assert_eq!(format_actionable_tips(&findings, true), "");

        let tips = format_actionable_tips(&findings, false);
        assert!(tips.contains("1 of 2 finding(s) can be safely auto-fixed with AST edits"));
        assert!(tips.contains("tt-inspect . --fix-dry-run (apply: --fix)"));
        assert!(tips.contains("--default-max-tokens 4096"));
        assert!(tips.contains("tt-inspect --explain model-deprecated"));

        // Manual-only findings do not advertise AST autofix, but still show --explain.
        let manual = vec![sample_finding(
            "agent-no-termination-condition",
            Severity::Critical,
        )];
        let manual_tips = format_actionable_tips(&manual, false);
        assert!(!manual_tips.contains("can be safely auto-fixed"));
        assert!(!manual_tips.contains("--default-max-tokens 4096"));
        assert!(manual_tips.contains("tt-inspect --explain agent-no-termination-condition"));
    }
}
