//! Standalone lightweight `tt-inspect` CLI binary.
//!
//! Compiles with only the tree-sitter Inspect rules, offline pricing catalog,
//! and diff/budget gates — zero async runtime, database, HTTP/TLS, or gateway
//! dependencies — so CI checks install and execute in seconds.
//!
//! Accepts both `tt-inspect <path> [flags]` and `tt-inspect inspect <path> [flags]`
//! (drop-in compatible with `tt inspect ...` invocations).

use std::path::{Path, PathBuf};
use std::process::Command as ProcCommand;

use anyhow::Context;
use clap::Parser;
use tt_inspect_core::Severity;

#[derive(Parser, Debug)]
#[command(
    name = "tt-inspect",
    version,
    about = "Scan codebases for LLM token waste and gate PRs on projected model cost diffs."
)]
struct Args {
    /// Path to scan (rule mode) or to scope the diff to (`--cost-diff` mode).
    #[arg(default_value = ".")]
    path: String,

    /// Fail the process if any finding meets or exceeds this severity
    /// (`low` | `medium` | `high` | `critical`).
    #[arg(long, default_value = "high")]
    fail_on: String,

    /// Output destination. Omitted or "-" writes to stdout.
    #[arg(long)]
    output: Option<String>,

    /// Output format for rule findings: `markdown` / `md` (default), `json`, or `sarif`.
    #[arg(long)]
    format: Option<String>,

    /// Cost-diff mode: estimate projected per-call cost delta of model ids
    /// added/removed in `git diff <base> -- <path>`.
    #[arg(long)]
    cost_diff: bool,

    /// Base git ref to diff against in `--cost-diff` mode.
    #[arg(long, default_value = "HEAD")]
    base: String,

    /// In `--cost-diff` mode, exit non-zero when a net cost increase is projected.
    #[arg(long)]
    fail_on_cost_increase: bool,

    /// In `--cost-diff` mode, path to `.tokentrimmer/budgets.toml`.
    #[arg(long, value_name = "PATH")]
    budget_file: Option<PathBuf>,

    /// Accepted for parity with `tt inspect --no-color`.
    #[arg(long)]
    no_color: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    Markdown,
    Json,
    Sarif,
}

fn output_format_for(output: Option<&str>) -> OutputFormat {
    match output {
        Some(p) if p.ends_with(".json") => OutputFormat::Json,
        Some(p) if p.ends_with(".sarif") => OutputFormat::Sarif,
        _ => OutputFormat::Markdown,
    }
}

fn inspect_output_format(
    explicit: Option<&str>,
    output: Option<&str>,
) -> anyhow::Result<OutputFormat> {
    match explicit {
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "md" | "markdown" => Ok(OutputFormat::Markdown),
            "json" => Ok(OutputFormat::Json),
            "sarif" => Ok(OutputFormat::Sarif),
            other => anyhow::bail!("unknown --format '{other}' (expected: md, json, sarif)"),
        },
        None => Ok(output_format_for(output)),
    }
}

fn run_inspect(
    path: &str,
    fail_on: &str,
    output: Option<&str>,
    format: Option<&str>,
) -> anyhow::Result<()> {
    let fail_on_sev = Severity::from_str_ci(fail_on).unwrap_or(Severity::High);

    let mut engine = tt_inspect_core::Engine::new();
    for rule in tt_inspect_rules_tier1::all_rules() {
        engine.add_rule(rule);
    }

    let findings = engine.scan(Path::new(path));
    let formatted = match inspect_output_format(format, output)? {
        OutputFormat::Json => tt_inspect_core::output::format_json(&findings),
        OutputFormat::Sarif => tt_inspect_core::output::format_sarif(&findings),
        OutputFormat::Markdown => tt_inspect_core::output::format_markdown(&findings),
    };

    match output {
        Some(p) if !p.is_empty() && p != "-" => {
            std::fs::write(p, &formatted)
                .map_err(|e| anyhow::anyhow!("failed to write output to {p}: {e}"))?;
            eprintln!("wrote {} finding(s) to {p}", findings.len());
        }
        _ => print!("{formatted}"),
    }

    let count = |s: Severity| findings.iter().filter(|f| f.severity == s).count();
    let (c, h, m, l) = (
        count(Severity::Critical),
        count(Severity::High),
        count(Severity::Medium),
        count(Severity::Low),
    );
    if findings.is_empty() {
        eprintln!("Clean — no findings");
    } else {
        eprintln!(
            "{} finding(s) · {c} critical · {h} high · {m} medium · {l} low",
            findings.len()
        );
    }

    let above_count = findings
        .iter()
        .filter(|f| f.severity.weight() >= fail_on_sev.weight())
        .count();
    if above_count > 0 {
        anyhow::bail!(
            "{above_count} finding(s) at or above {fail_on_sev:?} severity \
             (use --fail-on critical to disable gating)"
        );
    }
    Ok(())
}

fn run_cost_diff(
    path: &str,
    base: &str,
    output: Option<&str>,
    fail_on_cost_increase: bool,
    budget_file: Option<&Path>,
) -> anyhow::Result<()> {
    let out = ProcCommand::new("git")
        .args(["diff", base, "--", path])
        .output()
        .context("failed to run `git diff` — is git installed and is this a repo?")?;
    if !out.status.success() {
        anyhow::bail!(
            "`git diff {base} -- {path}` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let diff_text = String::from_utf8_lossy(&out.stdout);

    let repo_root = ProcCommand::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim().to_string()))
        .unwrap_or_else(|| PathBuf::from(path));
    let profile = tt_inspect_cli::cost_diff::CostProfile::load_from_repo(&repo_root);
    let report = tt_inspect_cli::cost_diff::analyze_with_profile(&diff_text, &profile);

    let budget_violations = match budget_file {
        Some(p) => {
            let budgets = tt_inspect_cli::budgets::BudgetFile::load(p)?;
            tt_inspect_cli::budgets::check(&report, &budgets)
        }
        None => Vec::new(),
    };

    let formatted = match output_format_for(output) {
        OutputFormat::Json => serde_json::to_string_pretty(&report)
            .unwrap_or_else(|e| format!("{{\"error\":\"serialize: {e}\"}}")),
        OutputFormat::Markdown | OutputFormat::Sarif => {
            let mut md = tt_inspect_cli::cost_diff::format_markdown_with_profile(&report, &profile);
            md.push_str(&tt_inspect_cli::budgets::format_violations(
                &budget_violations,
            ));
            md
        }
    };

    match output {
        Some(p) if !p.is_empty() && p != "-" => {
            std::fs::write(p, &formatted)
                .map_err(|e| anyhow::anyhow!("failed to write output to {p}: {e}"))?;
            eprintln!("wrote cost-diff report to {p}");
        }
        _ => print!("{formatted}"),
    }

    if report.is_increase() {
        eprintln!("Net +${:.6} per call projected", report.net_projected_usd);
    } else if report.net_projected_usd < 0.0 {
        eprintln!(
            "Net -${:.6} per call projected",
            report.net_projected_usd.abs()
        );
    } else {
        eprintln!("No net per-call cost change projected.");
    }

    if fail_on_cost_increase && report.is_increase() {
        anyhow::bail!(
            "projected per-call cost increase of +${:.6} \
             (use without --fail-on-cost-increase to report only)",
            report.net_projected_usd
        );
    }
    if !budget_violations.is_empty() {
        anyhow::bail!(
            "{} cost-budget violation(s) — see the report (remove --budget-file to report only)",
            budget_violations.len()
        );
    }
    Ok(())
}

fn normalized_argv() -> Vec<String> {
    let mut raw: Vec<String> = std::env::args().collect();
    // Allow drop-in `tt-inspect inspect <path> ...` syntax alongside `tt-inspect <path> ...`.
    if raw.get(1).is_some_and(|arg| arg == "inspect") {
        raw.remove(1);
    }
    raw
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse_from(normalized_argv());
    if args.cost_diff {
        run_cost_diff(
            &args.path,
            &args.base,
            args.output.as_deref(),
            args.fail_on_cost_increase,
            args.budget_file.as_deref(),
        )
    } else {
        run_inspect(
            &args.path,
            &args.fail_on,
            args.output.as_deref(),
            args.format.as_deref(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tt_inspect_core::Finding;

    fn sample_finding(rule_id: &str, severity: Severity, file: &str, line: u32) -> Finding {
        Finding {
            rule_id: rule_id.to_string(),
            severity,
            file: file.to_string(),
            line,
            message: format!("Issue from {rule_id}"),
            confidence: 0.9,
            fix_hint: Some("Apply cache_control".to_string()),
        }
    }

    #[test]
    fn format_flag_accepts_markdown_and_md_aliases() {
        assert_eq!(
            inspect_output_format(Some("markdown"), None).unwrap(),
            OutputFormat::Markdown
        );
        assert_eq!(
            inspect_output_format(Some("MD"), None).unwrap(),
            OutputFormat::Markdown
        );
        assert_eq!(
            inspect_output_format(Some("json"), None).unwrap(),
            OutputFormat::Json
        );
        assert_eq!(
            inspect_output_format(Some("sarif"), None).unwrap(),
            OutputFormat::Sarif
        );
        assert!(inspect_output_format(Some("xml"), None).is_err());
    }

    #[test]
    fn markdown_format_handles_zero_findings() {
        let out = tt_inspect_core::output::format_markdown(&[]);
        assert!(
            out.contains("No static-analysis issues found"),
            "unexpected zero-finding output: {out}"
        );
    }

    #[test]
    fn markdown_format_handles_mixed_severities_in_priority_order() {
        let findings = vec![
            sample_finding("r-low", Severity::Low, "app.ts", 10),
            sample_finding("r-crit", Severity::Critical, "app.ts", 2),
            sample_finding("r-med", Severity::Medium, "app.ts", 5),
            sample_finding("r-high", Severity::High, "app.ts", 8),
        ];
        let out = tt_inspect_core::output::format_markdown(&findings);
        assert!(out.contains("| Severity | Rule | Location | Message |"));
        assert!(out.contains("🔴 Critical"));
        assert!(out.contains("🟠 High"));
        assert!(out.contains("🟡 Medium"));
        assert!(out.contains("🔵 Low"));
        assert!(out.contains("`app.ts:2`"));
        assert!(out.contains("Apply cache_control"));
        assert!(out.find("r-crit").unwrap() < out.find("r-high").unwrap());
        assert!(out.find("r-high").unwrap() < out.find("r-med").unwrap());
        assert!(out.find("r-med").unwrap() < out.find("r-low").unwrap());
    }

    #[test]
    fn markdown_format_truncates_beyond_25_findings() {
        let findings: Vec<Finding> = (0..30u32)
            .map(|i| {
                let sev = if i < 5 {
                    Severity::High
                } else {
                    Severity::Medium
                };
                sample_finding(&format!("rule-{i:02}"), sev, "src/index.ts", i + 1)
            })
            .collect();
        let out = tt_inspect_core::output::format_markdown(&findings);
        assert!(
            out.contains("...and 5 more findings"),
            "expected truncation footer in:\n{out}"
        );
        let row_count = out
            .lines()
            .filter(|l| l.starts_with("| 🟠") || l.starts_with("| 🟡"))
            .count();
        assert_eq!(row_count, 25);
    }
}
