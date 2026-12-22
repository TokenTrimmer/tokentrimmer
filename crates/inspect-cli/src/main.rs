//! Standalone lightweight `tt-inspect` CLI binary.
//!
//! Compiles with only the tree-sitter Inspect rules, offline pricing catalog,
//! and diff/budget gates — zero async runtime, database, HTTP/TLS, or gateway
//! dependencies — so CI checks install and execute in seconds.
//!
//! Accepts `tt-inspect <path> [flags]`, `tt-inspect inspect <path> [flags]`
//! (drop-in compatible with `tt inspect ...` invocations),
//! `tt-inspect lsp` (real-time IDE Language Server over stdio), and
//! `tt-inspect init [flags]` (1-command CI & budget scaffolder).

use std::path::{Path, PathBuf};
use std::process::Command as ProcCommand;

use anyhow::Context;
use clap::{Parser, ValueEnum};
use tt_inspect_cli::baseline;
use tt_inspect_cli::config::{load_for_paths, resolve_settings, CliOverrides, FailOn, ScanScope};
use tt_inspect_cli::cost_diff::CostProfileOverrides;
use tt_inspect_cli::explain::{
    filter_catalog, format_actionable_tips, format_rule_explanation, format_rule_list,
    ListRulesFormat,
};
use tt_inspect_cli::fix::{
    format_dry_run_output, format_fix_summary, sarif_fixes_from_report, FixMode, FixOptions,
};
use tt_inspect_cli::git_diff::{
    fix_paths_scoped_with_filter_and_ignore, scan_paths_scoped_with_filter_and_ignore, DiffTarget,
    GitDiffScope,
};
use tt_inspect_cli::init::{format_init_summary, InitOptions, ProviderChoice, RepoVisibility};
use tt_inspect_core::Severity;

#[derive(Parser, Debug)]
#[command(
    name = "tt-inspect",
    version,
    long_version = tt_inspect_cli::review::identity(),
    about = "Scan codebases for LLM token waste and gate PRs on projected model cost diffs.",
    after_help = "Subcommands:\n  tt-inspect lsp               Start the real-time IDE Language Server (JSON-RPC 2.0 over stdio)\n  tt-inspect init [OPTIONS]    Scaffold .tokentrimmer/inspect.toml, .tokentrimmer/budgets.toml, GitHub Actions workflow, and optional .pre-commit-config.yaml\n  tt-inspect inspect [PATH...] Alias for `tt-inspect [PATH...]` (drop-in parity with `tt inspect`)"
)]
struct Args {
    /// Path(s) to scan (rule mode) or to scope the diff to (`--cost-diff` mode).
    /// Defaults to `.` when omitted.
    #[arg(value_name = "PATH")]
    paths: Vec<String>,

    /// Fail the process if any finding meets or exceeds this severity
    /// (`critical` | `high` | `medium` | `low` | `none`; defaults to
    /// `.tokentrimmer/inspect.toml` or `high`).
    #[arg(long)]
    fail_on: Option<String>,

    /// Output destination. Omitted or "-" writes to stdout.
    #[arg(long)]
    output: Option<String>,

    /// Output format for rule findings: `markdown` / `md` (default), `json`,
    /// `sarif`, `html`, `badge` (Shields.io endpoint JSON), `svg`,
    /// `github` / `gha` (GitHub Actions annotations), `compact`, or
    /// `review` (local, source-free JSON counts only; no upload).
    #[arg(long)]
    format: Option<String>,

    /// Explicit path to a `.tokentrimmer/inspect.toml` config file
    /// (overrides automatic upward discovery).
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with_all = ["no_config", "cost_diff", "list_rules", "explain"]
    )]
    config: Option<PathBuf>,

    /// Disable loading `.tokentrimmer/inspect.toml` (ignores any discovered
    /// repository config file).
    #[arg(
        long,
        conflicts_with_all = ["config", "cost_diff", "list_rules", "explain"]
    )]
    no_config: bool,

    /// Cost-diff mode: estimate projected per-call cost delta of model ids
    /// added/removed in `git diff <base> -- <path...>`.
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

    /// In `--cost-diff` mode, override representative input tokens per call.
    #[arg(long, value_name = "N", value_parser = parse_positive_u32)]
    input_tokens: Option<u32>,

    /// In `--cost-diff` mode, override representative output tokens per call.
    #[arg(long, value_name = "N", value_parser = parse_positive_u32)]
    output_tokens: Option<u32>,

    /// In `--cost-diff` mode, override number of turns per projected session (`>= 1`).
    #[arg(long, value_name = "N", value_parser = parse_positive_u32)]
    turns: Option<u32>,

    /// In `--cost-diff` mode, override prompt-cache hit fraction (`0.0..=1.0`).
    #[arg(long, value_name = "RATE", value_parser = parse_unit_rate)]
    cache_hit_rate: Option<f64>,

    /// Write a deterministic finding baseline snapshot (defaults to
    /// `.tokentrimmer/baseline.json`) and exit 0.
    #[arg(
        long,
        value_name = "PATH",
        num_args = 0..=1,
        default_missing_value = baseline::DEFAULT_BASELINE_PATH,
        conflicts_with_all = ["cost_diff", "baseline", "fix", "fix_dry_run"]
    )]
    write_baseline: Option<PathBuf>,

    /// Suppress findings already present in a baseline snapshot (ratchet mode);
    /// fails closed if the file is missing, unreadable, or invalid.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["cost_diff", "write_baseline"])]
    baseline: Option<PathBuf>,

    /// Apply deterministic, AST-verified autofixes in place, then re-scan and
    /// report applied vs remaining findings.
    #[arg(long, conflicts_with = "cost_diff")]
    fix: bool,

    /// Preview deterministic autofixes as a unified diff (or as SARIF 2.1.0
    /// `result.fixes` with `--format sarif`) without writing any files to disk.
    #[arg(long, conflicts_with = "cost_diff")]
    fix_dry_run: bool,

    /// Opt-in token ceiling used with `--fix` / `--fix-dry-run` to also autofix
    /// `output-no-max-tokens` (`max_tokens` for Anthropic, `max_output_tokens`
    /// for OpenAI Responses, `max_completion_tokens` for OpenAI Chat Completions).
    #[arg(
        long,
        value_name = "N",
        value_parser = parse_positive_u32,
        conflicts_with = "cost_diff"
    )]
    default_max_tokens: Option<u32>,

    /// Incremental git-diff mode: scan only files touched relative to `<REF>`
    /// and keep only findings on added/modified lines (`git diff -U0`).
    #[arg(
        long,
        value_name = "REF",
        conflicts_with_all = ["cost_diff", "changed_files_only", "staged"]
    )]
    changed_only: Option<String>,

    /// Incremental git-diff mode: scan only files added/copied/modified/renamed
    /// relative to `<REF>`, keeping all findings in those touched files.
    #[arg(
        long,
        value_name = "REF",
        conflicts_with_all = ["cost_diff", "changed_only", "staged"]
    )]
    changed_files_only: Option<String>,

    /// Incremental git-diff mode for pre-commit: scan only staged files and
    /// keep only findings on staged added/modified lines (`git diff --cached -U0`).
    #[arg(
        long,
        conflicts_with_all = ["cost_diff", "changed_only", "changed_files_only"]
    )]
    staged: bool,

    /// Run only the specified Tier-1 rule ID(s) (repeatable or comma-delimited).
    #[arg(
        long,
        value_name = "RULE_ID",
        value_delimiter = ',',
        conflicts_with = "cost_diff"
    )]
    only: Vec<String>,

    /// Exclude the specified Tier-1 rule ID(s) (repeatable or comma-delimited).
    #[arg(
        long,
        value_name = "RULE_ID",
        value_delimiter = ',',
        conflicts_with = "cost_diff"
    )]
    exclude: Vec<String>,

    /// Also run the experimental rules. They cover more patterns, and many of
    /// their findings are suggestions rather than problems.
    #[arg(long, conflicts_with = "cost_diff")]
    experimental: bool,

    /// Also scan test files, which are skipped by default.
    #[arg(long, conflicts_with = "cost_diff")]
    include_tests: bool,

    /// List all shipped Tier-1 rules in plain English (`--format table|markdown|json`)
    /// and exit 0.
    #[arg(
        long,
        conflicts_with_all = [
            "cost_diff",
            "explain",
            "fix",
            "fix_dry_run",
            "write_baseline",
            "baseline",
            "only",
            "exclude"
        ]
    )]
    list_rules: bool,

    /// With `--list-rules`, show only rules with default deterministic AST autofix support.
    #[arg(long, requires = "list_rules")]
    autofix_only: bool,

    /// With `--list-rules`, filter rules by category (`Prompt Cache`, `Agent Loops`,
    /// `Model Routing`, `Output Limits`, `Repo Config`).
    #[arg(long, value_name = "CAT", requires = "list_rules")]
    category: Option<String>,

    /// Print a plain-English explanation of a single rule (what it catches, why it
    /// costs money, how to fix it) and exit 0.
    #[arg(
        long,
        value_name = "RULE_ID",
        conflicts_with_all = [
            "cost_diff",
            "list_rules",
            "fix",
            "fix_dry_run",
            "write_baseline",
            "baseline",
            "only",
            "exclude"
        ]
    )]
    explain: Option<String>,

    /// Accepted for parity with `tt inspect --no-color`.
    #[arg(long)]
    no_color: bool,
}

#[derive(Parser, Debug)]
#[command(
    name = "tt-inspect lsp",
    version,
    about = "Run the real-time TokenTrimmer Inspect Language Server (LSP) over stdio."
)]
struct LspArgs {}

fn parse_positive_u32(raw: &str) -> Result<u32, String> {
    let val: u32 = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid integer '{raw}' (expected positive integer >= 1)"))?;
    if val == 0 {
        return Err("value must be >= 1".to_string());
    }
    Ok(val)
}

fn parse_unit_rate(raw: &str) -> Result<f64, String> {
    let val: f64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid float '{raw}' (expected number between 0.0 and 1.0)"))?;
    if !val.is_finite() || !(0.0..=1.0).contains(&val) {
        return Err(format!(
            "cache-hit-rate must be between 0.0 and 1.0 (got '{raw}')"
        ));
    }
    Ok(val)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CliProvider {
    Auto,
    Anthropic,
    Openai,
    Both,
}

impl From<CliProvider> for ProviderChoice {
    fn from(value: CliProvider) -> Self {
        match value {
            CliProvider::Auto => ProviderChoice::Auto,
            CliProvider::Anthropic => ProviderChoice::Anthropic,
            CliProvider::Openai => ProviderChoice::Openai,
            CliProvider::Both => ProviderChoice::Both,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CliVisibility {
    Private,
    Public,
}

impl From<CliVisibility> for RepoVisibility {
    fn from(value: CliVisibility) -> Self {
        match value {
            CliVisibility::Private => RepoVisibility::Private,
            CliVisibility::Public => RepoVisibility::Public,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "tt-inspect init",
    version,
    about = "Scaffold .tokentrimmer/inspect.toml, .tokentrimmer/budgets.toml, and a least-privilege GitHub Actions workflow."
)]
struct InitArgs {
    /// Target repository directory.
    #[arg(long, default_value = ".", value_name = "DIR")]
    path: PathBuf,

    /// Provider SDK hint (`auto` scans repo source files for Anthropic/OpenAI imports).
    #[arg(long, value_enum, default_value_t = CliProvider::Auto)]
    provider: CliProvider,

    /// Repository visibility: `private` uses PR comment findings (no GHAS required);
    /// `public` enables SARIF Code Scanning upload.
    #[arg(long, value_enum, default_value_t = CliVisibility::Private)]
    visibility: CliVisibility,

    /// Advisory mode: report cost increases and budget exceedances without failing PRs.
    #[arg(long)]
    advisory: bool,

    /// Emit a lightweight zero-third-party-action workflow running
    /// `tt-inspect . --format github --changed-only` (native PR annotations on
    /// private repos with zero GHAS; `contents: read` only).
    #[arg(long)]
    annotations_only: bool,

    /// Ceiling for `[global].max_pr_delta_usd` in `.tokentrimmer/budgets.toml`.
    #[arg(long, default_value_t = 5.0)]
    max_pr_delta_usd: f64,

    /// Ceiling for `[globs."src/**"].max_call_usd` in `.tokentrimmer/budgets.toml`.
    #[arg(long, default_value_t = 0.25)]
    max_call_usd: f64,

    /// Scaffold or update `.pre-commit-config.yaml` with the pinned `tt-inspect` hook.
    #[arg(long)]
    pre_commit: bool,

    /// Scaffold `.vscode/tasks.json` running `tt-inspect .` and print `tt-inspect lsp` editor guidance.
    #[arg(long)]
    vscode: bool,

    /// Overwrite existing `.tokentrimmer/inspect.toml`, `.tokentrimmer/budgets.toml`, workflow, pre-commit, or VS Code task files.
    #[arg(long)]
    force: bool,

    /// Print what would be written without creating or modifying any files.
    #[arg(long)]
    dry_run: bool,
}

impl From<&InitArgs> for InitOptions {
    fn from(a: &InitArgs) -> Self {
        Self {
            path: a.path.clone(),
            provider: a.provider.into(),
            visibility: a.visibility.into(),
            advisory: a.advisory,
            annotations_only: a.annotations_only,
            max_pr_delta_usd: a.max_pr_delta_usd,
            max_call_usd: a.max_call_usd,
            pre_commit: a.pre_commit,
            vscode: a.vscode,
            force: a.force,
            dry_run: a.dry_run,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    Markdown,
    Json,
    Sarif,
    Html,
    Badge,
    Svg,
    Github,
    Compact,
    Review,
}

fn output_format_for(output: Option<&str>) -> OutputFormat {
    match output {
        Some(p) if p.ends_with(".json") => OutputFormat::Json,
        Some(p) if p.ends_with(".sarif") => OutputFormat::Sarif,
        Some(p) if p.ends_with(".html") || p.ends_with(".htm") => OutputFormat::Html,
        Some(p) if p.ends_with(".svg") => OutputFormat::Svg,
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
            "html" => Ok(OutputFormat::Html),
            "badge" => Ok(OutputFormat::Badge),
            "svg" => Ok(OutputFormat::Svg),
            "github" | "gha" => Ok(OutputFormat::Github),
            "compact" => Ok(OutputFormat::Compact),
            "review" => Ok(OutputFormat::Review),
            other => anyhow::bail!(
                "unknown --format '{other}' (expected: md, json, sarif, html, badge, svg, github, compact, review)"
            ),
        },
        None => Ok(output_format_for(output)),
    }
}

fn resolve_paths(paths: &[String]) -> Vec<String> {
    if paths.is_empty() {
        vec![".".to_string()]
    } else {
        paths.to_vec()
    }
}

fn write_or_print(output: Option<&str>, content: &str, label: &str) -> anyhow::Result<()> {
    match output {
        Some(p) if !p.is_empty() && p != "-" => {
            std::fs::write(p, content)
                .map_err(|e| anyhow::anyhow!("failed to write {label} to {p}: {e}"))?;
            eprintln!("wrote {label} to {p}");
        }
        _ => print!("{content}"),
    }
    Ok(())
}

fn run_list_rules(
    category: Option<&str>,
    autofix_only: bool,
    format: Option<&str>,
    output: Option<&str>,
) -> anyhow::Result<()> {
    let fmt = ListRulesFormat::resolve(format, output)?;
    let rules = filter_catalog(category, autofix_only).map_err(|e| anyhow::anyhow!("{e}"))?;
    let rendered = format_rule_list(&rules, fmt);
    write_or_print(output, &rendered, "rule list")
}

fn run_explain(rule_id: &str, output: Option<&str>) -> anyhow::Result<()> {
    let card = format_rule_explanation(rule_id).map_err(|e| anyhow::anyhow!("{e}"))?;
    write_or_print(output, &card, "rule explanation")
}

#[allow(clippy::too_many_arguments)]
fn run_inspect(
    scope: ScanScope,
    paths: &[String],
    fail_on: Option<&str>,
    output: Option<&str>,
    format: Option<&str>,
    fix: bool,
    fix_dry_run: bool,
    default_max_tokens: Option<u32>,
    diff_target: Option<&DiffTarget>,
    write_baseline: Option<&Path>,
    baseline_path: Option<&Path>,
    only: &[String],
    exclude: &[String],
    config_path: Option<&Path>,
    no_config: bool,
) -> anyhow::Result<()> {
    let resolved = resolve_paths(paths);
    let path_bufs: Vec<PathBuf> = resolved.iter().map(PathBuf::from).collect();
    let out_format = inspect_output_format(format, output)?;

    if out_format == OutputFormat::Review && (fix || fix_dry_run || write_baseline.is_some()) {
        anyhow::bail!("--format review is scan-only; remove fix or baseline-write options");
    }

    // Fail-closed: load & validate `.tokentrimmer/inspect.toml` (or explicit --config)
    // before scanning, autofixing, or loading baselines.
    let loaded_config = load_for_paths(&path_bufs, config_path, no_config)?;
    let settings = resolve_settings(
        &CliOverrides {
            scope,
            scan_paths: &path_bufs,
            fail_on,
            only,
            exclude,
            default_max_tokens,
            baseline: baseline_path,
            write_baseline,
        },
        loaded_config.as_ref(),
    )?;

    let fix_opts = FixOptions {
        default_max_tokens: settings.default_max_tokens,
    };
    let rule_filter = settings.rule_filter.as_ref();
    let path_ignore = settings.path_ignore.as_ref();
    let diff_scope = diff_target
        .map(|target| GitDiffScope::collect(&path_bufs, target))
        .transpose()?;

    if let Some(write_path) = write_baseline {
        let findings = scan_paths_scoped_with_filter_and_ignore(
            &path_bufs,
            diff_scope.as_ref(),
            rule_filter,
            path_ignore,
        );
        let root = baseline::resolve_baseline_root(&path_bufs);
        let snapshot = baseline::build_baseline(&findings, &root);
        baseline::write_baseline(write_path, &snapshot)?;
        eprintln!(
            "wrote baseline with {} finding(s) ({} unique entries) to {}",
            findings.len(),
            snapshot.entries.len(),
            write_path.display()
        );
        return Ok(());
    }

    // Fail-closed: load and validate baseline before scanning or autofixing.
    let loaded_baseline = settings
        .baseline_path
        .as_deref()
        .map(baseline::load_baseline)
        .transpose()?;

    if fix_dry_run {
        let report = fix_paths_scoped_with_filter_and_ignore(
            &path_bufs,
            diff_scope.as_ref(),
            FixMode::DryRun,
            fix_opts,
            rule_filter,
            path_ignore,
        )?;
        let out_text = if out_format == OutputFormat::Sarif {
            let sarif_fixes = sarif_fixes_from_report(&report);
            tt_inspect_core::output::format_sarif_with_fixes(&report.initial_findings, &sarif_fixes)
        } else {
            format_dry_run_output(&report)
        };
        match output {
            Some(p) if !p.is_empty() && p != "-" => {
                std::fs::write(p, &out_text)
                    .map_err(|e| anyhow::anyhow!("failed to write dry-run output to {p}: {e}"))?;
                eprintln!("wrote dry-run preview to {p}");
            }
            _ => print!("{out_text}"),
        }
        eprint!("{}", format_fix_summary(&report));
        return Ok(());
    }

    let scanned_findings = if fix {
        let report = fix_paths_scoped_with_filter_and_ignore(
            &path_bufs,
            diff_scope.as_ref(),
            FixMode::Apply,
            fix_opts,
            rule_filter,
            path_ignore,
        )?;
        eprint!("{}", format_fix_summary(&report));
        report.remaining_findings
    } else {
        scan_paths_scoped_with_filter_and_ignore(
            &path_bufs,
            diff_scope.as_ref(),
            rule_filter,
            path_ignore,
        )
    };

    let findings = if let Some(ref base) = loaded_baseline {
        let root = baseline::resolve_baseline_root(&path_bufs);
        let filtered = baseline::apply_baseline(scanned_findings, base, &root);
        if filtered.suppressed_count > 0 || filtered.resolved_count > 0 {
            eprintln!(
                "baseline: {} suppressed · {} resolved (run --write-baseline to ratchet)",
                filtered.suppressed_count, filtered.resolved_count
            );
        }
        filtered.remaining
    } else {
        scanned_findings
    };
    let formatted = match out_format {
        OutputFormat::Review => tt_inspect_cli::review::format_review(&findings)?,
        OutputFormat::Json => tt_inspect_core::output::format_json(&findings),
        OutputFormat::Sarif => tt_inspect_core::output::format_sarif(&findings),
        OutputFormat::Html => tt_inspect_core::output::format_html(&findings),
        OutputFormat::Badge => tt_inspect_core::output::format_badge(&findings),
        OutputFormat::Svg => tt_inspect_core::output::format_svg(&findings),
        OutputFormat::Github => tt_inspect_core::output::format_github(&findings),
        OutputFormat::Compact => tt_inspect_core::output::format_compact(&findings),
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

    let tips = format_actionable_tips(&findings, fix);
    if !tips.is_empty() {
        eprint!("{tips}");
    }

    if let FailOn::Severity(fail_on_sev) = settings.fail_on {
        let above_count = findings
            .iter()
            .filter(|f| settings.fail_on.triggers(f.severity))
            .count();
        if above_count > 0 {
            anyhow::bail!(
                "{above_count} finding(s) at or above {fail_on_sev:?} severity \
                 (use --fail-on none to disable gating)"
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_cost_diff(
    paths: &[String],
    base: &str,
    output: Option<&str>,
    format: Option<&str>,
    fail_on_cost_increase: bool,
    budget_file: Option<&Path>,
    profile_overrides: CostProfileOverrides,
) -> anyhow::Result<()> {
    let resolved = resolve_paths(paths);
    let out_format = inspect_output_format(format, output)?;
    if out_format == OutputFormat::Review {
        anyhow::bail!("--format review does not support --cost-diff");
    }
    let mut git_args = vec!["diff".to_string(), base.to_string(), "--".to_string()];
    git_args.extend(resolved.iter().cloned());

    let out = ProcCommand::new("git")
        .args(&git_args)
        .output()
        .context("failed to run `git diff` — is git installed and is this a repo?")?;
    if !out.status.success() {
        anyhow::bail!(
            "`git diff {base} -- {}` failed: {}",
            resolved.join(" "),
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
        .unwrap_or_else(|| PathBuf::from(&resolved[0]));
    let profile = tt_inspect_cli::cost_diff::CostProfile::load_from_repo(&repo_root)
        .with_overrides(profile_overrides);
    let report = tt_inspect_cli::cost_diff::analyze_with_profile(&diff_text, &profile);

    let (budget_violations, budget_warn_only) = match budget_file {
        Some(p) => {
            let budgets = tt_inspect_cli::budgets::BudgetFile::load(p)?;
            let warn_only = budgets.is_warn_only();
            (tt_inspect_cli::budgets::check(&report, &budgets), warn_only)
        }
        None => (Vec::new(), false),
    };

    let formatted = match out_format {
        OutputFormat::Review => anyhow::bail!("review is a rule-scan format"),
        OutputFormat::Json => serde_json::to_string_pretty(&report)
            .unwrap_or_else(|e| format!("{{\"error\":\"serialize: {e}\"}}")),
        OutputFormat::Markdown
        | OutputFormat::Sarif
        | OutputFormat::Html
        | OutputFormat::Badge
        | OutputFormat::Svg
        | OutputFormat::Github
        | OutputFormat::Compact => {
            let mut md = tt_inspect_cli::cost_diff::format_markdown_with_profile(&report, &profile);
            md.push_str(&tt_inspect_cli::budgets::format_violations_with_mode(
                &budget_violations,
                budget_warn_only,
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
    if profile.is_session_mode() {
        let turns = profile.normalized_turns();
        let pct = (profile.normalized_cache_hit_rate() * 100.0).round() as u32;
        let cached = report.net_projected_cached_usd;
        if cached > 0.0 {
            eprintln!("Session ({turns} turns, {pct}% cached): +${cached:.6} projected");
        } else if cached < 0.0 {
            eprintln!(
                "Session ({turns} turns, {pct}% cached): -${:.6} projected",
                cached.abs()
            );
        } else {
            eprintln!("Session ({turns} turns, {pct}% cached): no net cost change projected.");
        }
    }

    if fail_on_cost_increase && report.is_increase() {
        anyhow::bail!(
            "projected per-call cost increase of +${:.6} \
             (use without --fail-on-cost-increase to report only)",
            report.net_projected_usd
        );
    }
    if !budget_violations.is_empty() && !budget_warn_only {
        anyhow::bail!(
            "{} cost-budget violation(s) — see the report (remove --budget-file to report only)",
            budget_violations.len()
        );
    }
    Ok(())
}

fn run_init(args: &InitArgs) -> anyhow::Result<()> {
    let opts = InitOptions::from(args);
    let outcome = tt_inspect_cli::init::scaffold(&opts)?;
    print!("{}", format_init_summary(&outcome, &opts));
    Ok(())
}

fn normalize_inspect_argv(mut raw: Vec<String>) -> Vec<String> {
    // Allow drop-in `tt-inspect inspect <path> ...` syntax alongside `tt-inspect <path> ...`.
    if raw.get(1).is_some_and(|arg| arg == "inspect") {
        raw.remove(1);
    }
    raw
}

fn init_argv_if_requested(raw: &[String]) -> Option<Vec<String>> {
    if raw.get(1).is_some_and(|arg| arg == "init") {
        let mut out = Vec::with_capacity(raw.len().saturating_sub(1));
        out.push("tt-inspect init".to_string());
        out.extend(raw.iter().skip(2).cloned());
        Some(out)
    } else if raw.get(1).is_some_and(|arg| arg == "inspect")
        && raw.get(2).is_some_and(|arg| arg == "init")
    {
        let mut out = Vec::with_capacity(raw.len().saturating_sub(2));
        out.push("tt-inspect init".to_string());
        out.extend(raw.iter().skip(3).cloned());
        Some(out)
    } else {
        None
    }
}

fn lsp_argv_if_requested(raw: &[String]) -> Option<Vec<String>> {
    if raw.get(1).is_some_and(|arg| arg == "lsp") {
        let mut out = Vec::with_capacity(raw.len().saturating_sub(1));
        out.push("tt-inspect lsp".to_string());
        out.extend(raw.iter().skip(2).cloned());
        Some(out)
    } else if raw.get(1).is_some_and(|arg| arg == "inspect")
        && raw.get(2).is_some_and(|arg| arg == "lsp")
    {
        let mut out = Vec::with_capacity(raw.len().saturating_sub(2));
        out.push("tt-inspect lsp".to_string());
        out.extend(raw.iter().skip(3).cloned());
        Some(out)
    } else {
        None
    }
}

fn resolve_diff_target(
    changed_only: Option<&str>,
    changed_files_only: Option<&str>,
    staged: bool,
) -> Option<DiffTarget> {
    if staged {
        Some(DiffTarget::Staged)
    } else if let Some(base_ref) = changed_only {
        Some(DiffTarget::ChangedLines {
            base_ref: base_ref.to_string(),
        })
    } else {
        changed_files_only.map(|base_ref| DiffTarget::ChangedFilesOnly {
            base_ref: base_ref.to_string(),
        })
    }
}

fn main() -> anyhow::Result<()> {
    let raw: Vec<String> = std::env::args().collect();
    if let Some(init_argv) = init_argv_if_requested(&raw) {
        let init_args = InitArgs::parse_from(init_argv);
        return run_init(&init_args);
    }
    if let Some(lsp_argv) = lsp_argv_if_requested(&raw) {
        let _lsp_args = LspArgs::parse_from(lsp_argv);
        return tt_inspect_cli::lsp::run_stdio();
    }

    let args = Args::parse_from(normalize_inspect_argv(raw));
    if args.list_rules {
        return run_list_rules(
            args.category.as_deref(),
            args.autofix_only,
            args.format.as_deref(),
            args.output.as_deref(),
        );
    }
    if let Some(rule_id) = args.explain.as_deref() {
        return run_explain(rule_id, args.output.as_deref());
    }
    if args.cost_diff {
        let profile_overrides = CostProfileOverrides {
            input_tokens: args.input_tokens,
            output_tokens: args.output_tokens,
            turns: args.turns,
            cache_hit_rate: args.cache_hit_rate,
        };
        run_cost_diff(
            &args.paths,
            &args.base,
            args.output.as_deref(),
            args.format.as_deref(),
            args.fail_on_cost_increase,
            args.budget_file.as_deref(),
            profile_overrides,
        )
    } else {
        let diff_target = resolve_diff_target(
            args.changed_only.as_deref(),
            args.changed_files_only.as_deref(),
            args.staged,
        );
        run_inspect(
            ScanScope {
                experimental: args.experimental,
                include_tests: args.include_tests,
            },
            &args.paths,
            args.fail_on.as_deref(),
            args.output.as_deref(),
            args.format.as_deref(),
            args.fix,
            args.fix_dry_run,
            args.default_max_tokens,
            diff_target.as_ref(),
            args.write_baseline.as_deref(),
            args.baseline.as_deref(),
            &args.only,
            &args.exclude,
            args.config.as_deref(),
            args.no_config,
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
    fn format_flag_accepts_all_supported_formats_and_extensions() {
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
        assert_eq!(
            inspect_output_format(Some("html"), None).unwrap(),
            OutputFormat::Html
        );
        assert_eq!(
            inspect_output_format(Some("badge"), None).unwrap(),
            OutputFormat::Badge
        );
        assert_eq!(
            inspect_output_format(Some("svg"), None).unwrap(),
            OutputFormat::Svg
        );
        assert_eq!(
            inspect_output_format(Some("github"), None).unwrap(),
            OutputFormat::Github
        );
        assert_eq!(
            inspect_output_format(Some("GHA"), None).unwrap(),
            OutputFormat::Github
        );
        assert_eq!(
            inspect_output_format(Some("compact"), None).unwrap(),
            OutputFormat::Compact
        );
        assert_eq!(
            inspect_output_format(None, Some("audit.html")).unwrap(),
            OutputFormat::Html
        );
        assert_eq!(
            inspect_output_format(None, Some("status.svg")).unwrap(),
            OutputFormat::Svg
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

    #[test]
    fn cli_preserves_direct_and_inspect_subcommand_compatibility() {
        let direct_raw = vec![
            "tt-inspect".to_string(),
            ".".to_string(),
            "--fail-on".to_string(),
            "medium".to_string(),
        ];
        assert!(init_argv_if_requested(&direct_raw).is_none());
        let direct = Args::try_parse_from(normalize_inspect_argv(direct_raw)).unwrap();
        assert_eq!(resolve_paths(&direct.paths), vec!["."]);
        assert_eq!(direct.fail_on.as_deref(), Some("medium"));
        assert!(!direct.cost_diff);

        // No explicit path defaults to ".".
        let empty_raw = vec!["tt-inspect".to_string()];
        let empty = Args::try_parse_from(normalize_inspect_argv(empty_raw)).unwrap();
        assert_eq!(resolve_paths(&empty.paths), vec!["."]);

        // Multiple filenames (as passed by pre-commit pass_filenames: true).
        let multi_raw: Vec<String> = ["tt-inspect", "--fix", "src/a.py", "src/b.ts"]
            .into_iter()
            .map(String::from)
            .collect();
        let multi = Args::try_parse_from(normalize_inspect_argv(multi_raw)).unwrap();
        assert_eq!(resolve_paths(&multi.paths), vec!["src/a.py", "src/b.ts"]);
        assert!(multi.fix);

        let compat_raw = vec![
            "tt-inspect".to_string(),
            "inspect".to_string(),
            "src".to_string(),
            "--cost-diff".to_string(),
            "--base".to_string(),
            "origin/main".to_string(),
        ];
        assert!(init_argv_if_requested(&compat_raw).is_none());
        let compat = Args::try_parse_from(normalize_inspect_argv(compat_raw)).unwrap();
        assert_eq!(resolve_paths(&compat.paths), vec!["src"]);
        assert!(compat.cost_diff);
        assert_eq!(compat.base, "origin/main");
    }

    #[test]
    fn cli_dispatches_init_subcommand_with_defaults_and_flags() {
        let defaults_raw = vec!["tt-inspect".to_string(), "init".to_string()];
        let init_argv = init_argv_if_requested(&defaults_raw).expect("must detect init");
        let parsed = InitArgs::try_parse_from(init_argv).unwrap();
        assert_eq!(parsed.path, PathBuf::from("."));
        assert_eq!(parsed.provider, CliProvider::Auto);
        assert_eq!(parsed.visibility, CliVisibility::Private);
        assert!(!parsed.advisory);
        assert_eq!(parsed.max_pr_delta_usd, 5.0);
        assert_eq!(parsed.max_call_usd, 0.25);
        assert!(!parsed.pre_commit);
        assert!(!parsed.force);
        assert!(!parsed.dry_run);

        let custom_raw: Vec<String> = [
            "tt-inspect",
            "init",
            "--path",
            "/tmp/repo",
            "--provider",
            "both",
            "--visibility",
            "public",
            "--advisory",
            "--max-pr-delta-usd",
            "1.25",
            "--max-call-usd",
            "0.05",
            "--pre-commit",
            "--force",
            "--dry-run",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let custom_argv = init_argv_if_requested(&custom_raw).expect("must detect init");
        let custom = InitArgs::try_parse_from(custom_argv).unwrap();
        assert_eq!(custom.path, PathBuf::from("/tmp/repo"));
        assert_eq!(custom.provider, CliProvider::Both);
        assert_eq!(custom.visibility, CliVisibility::Public);
        assert!(custom.advisory);
        assert_eq!(custom.max_pr_delta_usd, 1.25);
        assert_eq!(custom.max_call_usd, 0.05);
        assert!(custom.pre_commit);
        assert!(custom.force);
        assert!(custom.dry_run);
    }

    #[test]
    fn cli_parses_fix_and_default_max_tokens_and_rejects_invalid_values() {
        let fix_raw: Vec<String> = ["tt-inspect", "src", "--fix", "--default-max-tokens", "1024"]
            .into_iter()
            .map(String::from)
            .collect();
        let parsed = Args::try_parse_from(normalize_inspect_argv(fix_raw)).unwrap();
        assert_eq!(resolve_paths(&parsed.paths), vec!["src"]);
        assert!(parsed.fix);
        assert!(!parsed.fix_dry_run);
        assert_eq!(parsed.default_max_tokens, Some(1024));

        let dry_raw: Vec<String> = [
            "tt-inspect",
            "inspect",
            "src",
            "--fix-dry-run",
            "--format",
            "sarif",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed_dry = Args::try_parse_from(normalize_inspect_argv(dry_raw)).unwrap();
        assert_eq!(resolve_paths(&parsed_dry.paths), vec!["src"]);
        assert!(!parsed_dry.fix);
        assert!(parsed_dry.fix_dry_run);
        assert_eq!(parsed_dry.format.as_deref(), Some("sarif"));

        // Zero is rejected for --default-max-tokens.
        let zero_raw: Vec<String> = ["tt-inspect", ".", "--fix", "--default-max-tokens", "0"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(Args::try_parse_from(normalize_inspect_argv(zero_raw)).is_err());

        let conflict_raw: Vec<String> = ["tt-inspect", ".", "--cost-diff", "--fix"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(Args::try_parse_from(normalize_inspect_argv(conflict_raw)).is_err());
    }

    #[test]
    fn run_inspect_emits_html_badge_svg_and_sarif_fix_dry_run_files() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let py_file = src_dir.join("app.py");
        std::fs::write(
            &py_file,
            r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-4-0613",
    max_completion_tokens=256,
    messages=[{"role": "user", "content": "hi"}],
)
"#,
        )
        .unwrap();

        let paths = vec![py_file.to_string_lossy().into_owned()];

        let html_out = tmp.path().join("report.html");
        run_inspect(
            ScanScope::default(),
            &paths,
            Some("critical"),
            Some(html_out.to_str().unwrap()),
            Some("html"),
            false,
            false,
            None,
            None,
            None,
            None,
            &[],
            &[],
            None,
            true,
        )
        .unwrap();
        let html = std::fs::read_to_string(&html_out).unwrap();
        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("model-deprecated"));

        let badge_out = tmp.path().join("badge.json");
        run_inspect(
            ScanScope::default(),
            &paths,
            Some("critical"),
            Some(badge_out.to_str().unwrap()),
            Some("badge"),
            false,
            false,
            None,
            None,
            None,
            None,
            &[],
            &[],
            None,
            true,
        )
        .unwrap();
        let badge: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&badge_out).unwrap()).unwrap();
        assert_eq!(badge["schemaVersion"], 1);
        assert_eq!(badge["label"], "tt-inspect");
        assert_eq!(badge["color"], "red");

        let svg_out = tmp.path().join("badge.svg");
        run_inspect(
            ScanScope::default(),
            &paths,
            Some("critical"),
            Some(svg_out.to_str().unwrap()),
            Some("svg"),
            false,
            false,
            None,
            None,
            None,
            None,
            &[],
            &[],
            None,
            true,
        )
        .unwrap();
        let svg = std::fs::read_to_string(&svg_out).unwrap();
        assert!(svg.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\""));
        assert!(svg.contains("finding"));

        let sarif_out = tmp.path().join("fixes.sarif");
        run_inspect(
            ScanScope::default(),
            &paths,
            Some("critical"),
            Some(sarif_out.to_str().unwrap()),
            Some("sarif"),
            false,
            true,
            None,
            None,
            None,
            None,
            &[],
            &[],
            None,
            true,
        )
        .unwrap();
        let sarif: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&sarif_out).unwrap()).unwrap();
        let results = sarif["runs"][0]["results"].as_array().unwrap();
        let dep = results
            .iter()
            .find(|r| r["ruleId"] == "model-deprecated")
            .expect("model-deprecated result present");
        assert_eq!(dep["properties"]["autofixable"], true);
        assert_eq!(dep["fixes"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn cli_dispatches_lsp_and_parses_incremental_diff_flags() {
        let lsp_raw = vec!["tt-inspect".to_string(), "lsp".to_string()];
        let lsp_argv = lsp_argv_if_requested(&lsp_raw).expect("must detect lsp");
        assert!(LspArgs::try_parse_from(lsp_argv).is_ok());

        let compat_lsp_raw = vec![
            "tt-inspect".to_string(),
            "inspect".to_string(),
            "lsp".to_string(),
        ];
        let compat_argv = lsp_argv_if_requested(&compat_lsp_raw).expect("must detect inspect lsp");
        assert!(LspArgs::try_parse_from(compat_argv).is_ok());

        let changed_raw: Vec<String> = ["tt-inspect", ".", "--changed-only", "origin/main"]
            .into_iter()
            .map(String::from)
            .collect();
        let parsed = Args::try_parse_from(normalize_inspect_argv(changed_raw)).unwrap();
        assert_eq!(parsed.changed_only.as_deref(), Some("origin/main"));
        assert_eq!(
            resolve_diff_target(
                parsed.changed_only.as_deref(),
                parsed.changed_files_only.as_deref(),
                parsed.staged
            ),
            Some(DiffTarget::ChangedLines {
                base_ref: "origin/main".to_string()
            })
        );

        let files_raw: Vec<String> = ["tt-inspect", "--changed-files-only", "HEAD~1", "--fix"]
            .into_iter()
            .map(String::from)
            .collect();
        let parsed_files = Args::try_parse_from(normalize_inspect_argv(files_raw)).unwrap();
        assert_eq!(parsed_files.changed_files_only.as_deref(), Some("HEAD~1"));
        assert!(parsed_files.fix);

        let staged_raw: Vec<String> = ["tt-inspect", "--staged", "--format", "json"]
            .into_iter()
            .map(String::from)
            .collect();
        let parsed_staged = Args::try_parse_from(normalize_inspect_argv(staged_raw)).unwrap();
        assert!(parsed_staged.staged);
        assert_eq!(
            resolve_diff_target(None, None, parsed_staged.staged),
            Some(DiffTarget::Staged)
        );

        // Mutually exclusive diff modes fail cleanly.
        let conflict: Vec<String> = ["tt-inspect", "--staged", "--changed-only", "HEAD"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(Args::try_parse_from(normalize_inspect_argv(conflict)).is_err());
    }

    #[test]
    fn cli_parses_baseline_cost_profile_and_vscode_flags() {
        // Default --write-baseline path.
        let wb_default: Vec<String> = ["tt-inspect", ".", "--write-baseline"]
            .into_iter()
            .map(String::from)
            .collect();
        let parsed_wb = Args::try_parse_from(normalize_inspect_argv(wb_default)).unwrap();
        assert_eq!(
            parsed_wb.write_baseline,
            Some(PathBuf::from(".tokentrimmer/baseline.json"))
        );

        // Explicit --write-baseline custom path.
        let wb_custom: Vec<String> = ["tt-inspect", ".", "--write-baseline", "custom-base.json"]
            .into_iter()
            .map(String::from)
            .collect();
        let parsed_wb_custom = Args::try_parse_from(normalize_inspect_argv(wb_custom)).unwrap();
        assert_eq!(
            parsed_wb_custom.write_baseline,
            Some(PathBuf::from("custom-base.json"))
        );

        // --baseline path.
        let base_raw: Vec<String> = [
            "tt-inspect",
            ".",
            "--baseline",
            ".tokentrimmer/baseline.json",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed_base = Args::try_parse_from(normalize_inspect_argv(base_raw)).unwrap();
        assert_eq!(
            parsed_base.baseline,
            Some(PathBuf::from(".tokentrimmer/baseline.json"))
        );

        // --write-baseline conflicts with --baseline and --cost-diff.
        let wb_conflict: Vec<String> = [
            "tt-inspect",
            ".",
            "--write-baseline",
            "--baseline",
            "a.json",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(Args::try_parse_from(normalize_inspect_argv(wb_conflict)).is_err());

        // Multi-turn cache-aware cost-diff flags.
        let cd_raw: Vec<String> = [
            "tt-inspect",
            ".",
            "--cost-diff",
            "--input-tokens",
            "8000",
            "--output-tokens",
            "1200",
            "--turns",
            "10",
            "--cache-hit-rate",
            "0.85",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed_cd = Args::try_parse_from(normalize_inspect_argv(cd_raw)).unwrap();
        assert!(parsed_cd.cost_diff);
        assert_eq!(parsed_cd.input_tokens, Some(8000));
        assert_eq!(parsed_cd.output_tokens, Some(1200));
        assert_eq!(parsed_cd.turns, Some(10));
        assert_eq!(parsed_cd.cache_hit_rate, Some(0.85));

        // Out-of-range --cache-hit-rate and zero --turns are rejected.
        let bad_rate: Vec<String> = ["tt-inspect", ".", "--cost-diff", "--cache-hit-rate", "1.5"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(Args::try_parse_from(normalize_inspect_argv(bad_rate)).is_err());

        let bad_turns: Vec<String> = ["tt-inspect", ".", "--cost-diff", "--turns", "0"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(Args::try_parse_from(normalize_inspect_argv(bad_turns)).is_err());

        // `tt-inspect init --vscode --annotations-only`.
        let init_vscode: Vec<String> = ["tt-inspect", "init", "--vscode", "--annotations-only"]
            .into_iter()
            .map(String::from)
            .collect();
        let init_argv = init_argv_if_requested(&init_vscode).unwrap();
        let parsed_init = InitArgs::try_parse_from(init_argv).unwrap();
        assert!(parsed_init.vscode);
        assert!(parsed_init.annotations_only);
        let init_opts = InitOptions::from(&parsed_init);
        assert!(init_opts.vscode);
        assert!(init_opts.annotations_only);
    }

    #[test]
    fn cli_parses_only_exclude_list_rules_and_explain_flags() {
        let filter_raw: Vec<String> = [
            "tt-inspect",
            ".",
            "--only",
            "model-deprecated,output-n-greater-than-one",
            "--only",
            "output-no-max-tokens",
            "--exclude",
            "output-no-max-tokens",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed = Args::try_parse_from(normalize_inspect_argv(filter_raw)).unwrap();
        assert_eq!(
            parsed.only,
            vec![
                "model-deprecated",
                "output-n-greater-than-one",
                "output-no-max-tokens"
            ]
        );
        assert_eq!(parsed.exclude, vec!["output-no-max-tokens"]);

        let list_raw: Vec<String> = [
            "tt-inspect",
            "--list-rules",
            "--autofix-only",
            "--category",
            "Prompt Cache",
            "--format",
            "json",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed_list = Args::try_parse_from(normalize_inspect_argv(list_raw)).unwrap();
        assert!(parsed_list.list_rules);
        assert!(parsed_list.autofix_only);
        assert_eq!(parsed_list.category.as_deref(), Some("Prompt Cache"));
        assert_eq!(parsed_list.format.as_deref(), Some("json"));

        let explain_raw: Vec<String> = ["tt-inspect", "--explain", "model-deprecated"]
            .into_iter()
            .map(String::from)
            .collect();
        let parsed_explain = Args::try_parse_from(normalize_inspect_argv(explain_raw)).unwrap();
        assert_eq!(parsed_explain.explain.as_deref(), Some("model-deprecated"));

        // `--autofix-only` requires `--list-rules`.
        let invalid_auto: Vec<String> = ["tt-inspect", "--autofix-only"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(Args::try_parse_from(normalize_inspect_argv(invalid_auto)).is_err());

        // `--list-rules` conflicts with `--explain`.
        let conflict: Vec<String> = [
            "tt-inspect",
            "--list-rules",
            "--explain",
            "model-deprecated",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(Args::try_parse_from(normalize_inspect_argv(conflict)).is_err());
    }

    #[test]
    fn run_inspect_filters_rules_and_list_or_explain_write_clean_output() {
        let tmp = tempfile::tempdir().unwrap();
        let py_file = tmp.path().join("app.py");
        std::fs::write(
            &py_file,
            r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-4-0613",
    n=3,
    max_completion_tokens=256,
    messages=[{"role": "user", "content": "hi"}],
)
"#,
        )
        .unwrap();

        let paths = vec![py_file.to_string_lossy().into_owned()];
        let json_out = tmp.path().join("filtered.json");
        run_inspect(
            ScanScope::default(),
            &paths,
            Some("critical"),
            Some(json_out.to_str().unwrap()),
            Some("json"),
            false,
            false,
            None,
            None,
            None,
            None,
            &["output-n-greater-than-one".to_string()],
            &[],
            None,
            true,
        )
        .unwrap();
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&json_out).unwrap()).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["rule_id"], "output-n-greater-than-one");

        // Unknown rule fails closed with suggestion.
        let bad_err = run_inspect(
            ScanScope::default(),
            &paths,
            Some("critical"),
            Some(json_out.to_str().unwrap()),
            Some("json"),
            false,
            false,
            None,
            None,
            None,
            None,
            &["model-deprected".to_string()],
            &[],
            None,
            true,
        )
        .unwrap_err();
        assert!(bad_err
            .to_string()
            .contains("did you mean 'model-deprecated'?"));

        // --list-rules JSON output writes all 45 rules cleanly.
        let rules_json = tmp.path().join("rules.json");
        run_list_rules(
            None,
            false,
            Some("json"),
            Some(rules_json.to_str().unwrap()),
        )
        .unwrap();
        let rules_arr: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&rules_json).unwrap()).unwrap();
        assert_eq!(rules_arr.as_array().unwrap().len(), 45);

        // --explain writes plain-English card and fails closed on typo.
        let card_path = tmp.path().join("explain.txt");
        run_explain("model-deprecated", Some(card_path.to_str().unwrap())).unwrap();
        let card = std::fs::read_to_string(&card_path).unwrap();
        assert!(card.contains("Why it costs money:"));
        assert!(card.contains("https://tokentrimmer.com/inspect/model-deprecated"));

        let explain_err = run_explain("model-deprected", None).unwrap_err();
        assert!(explain_err
            .to_string()
            .contains("did you mean 'model-deprecated'?"));
    }

    #[test]
    fn run_inspect_discovers_config_applies_ignore_paths_cli_precedence_and_emits_github_and_compact(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".tokentrimmer")).unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::create_dir_all(tmp.path().join("ignored")).unwrap();
        std::fs::write(
            tmp.path().join("pyproject.toml"),
            "[project]\nname = \"demo\"\n",
        )
        .unwrap();
        std::fs::write(tmp.path().join("AGENTS.md"), "# guide\n").unwrap();

        let bad_code = r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-4-0613",
    n=3,
    max_completion_tokens=256,
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        std::fs::write(tmp.path().join("src/app.py"), bad_code).unwrap();
        std::fs::write(tmp.path().join("ignored/legacy.py"), bad_code).unwrap();
        std::fs::write(
            tmp.path().join(".tokentrimmer/inspect.toml"),
            r#"
experimental = true
exclude = ["model-deprecated"]
ignore_paths = ["ignored/**"]
fail_on = "none"
"#,
        )
        .unwrap();

        let paths = vec![tmp.path().to_string_lossy().into_owned()];

        // 1. Auto-discovered config suppresses `model-deprecated`, ignores `ignored/**`,
        //    sets fail_on = "none" (exits Ok despite High finding), and emits GitHub format.
        let gh_out = tmp.path().join("out.gha");
        run_inspect(
            ScanScope::default(),
            &paths,
            None,
            Some(gh_out.to_str().unwrap()),
            Some("gha"),
            false,
            false,
            None,
            None,
            None,
            None,
            &[],
            &[],
            None,
            false,
        )
        .unwrap();
        let gh = std::fs::read_to_string(&gh_out).unwrap();
        assert!(gh.contains("::warning file="), "gh = {gh}");
        assert!(gh.contains("title=output-n-greater-than-one"), "gh = {gh}");
        assert!(
            !gh.contains("model-deprecated"),
            "excluded rule leaked: {gh}"
        );
        assert!(!gh.contains("legacy.py"), "ignored path leaked: {gh}");

        // 2. Compact format emits one line per finding.
        let compact_out = tmp.path().join("out.compact");
        run_inspect(
            ScanScope::default(),
            &paths,
            None,
            Some(compact_out.to_str().unwrap()),
            Some("compact"),
            false,
            false,
            None,
            None,
            None,
            None,
            &[],
            &[],
            None,
            false,
        )
        .unwrap();
        let compact = std::fs::read_to_string(&compact_out).unwrap();
        assert_eq!(compact.lines().count(), 1, "compact = {compact}");
        assert!(compact.contains("[medium] output-n-greater-than-one:"));

        // 3. Explicit CLI `--fail-on medium` overrides config `fail_on = "none"`.
        let err = run_inspect(
            ScanScope::default(),
            &paths,
            Some("medium"),
            Some(compact_out.to_str().unwrap()),
            Some("compact"),
            false,
            false,
            None,
            None,
            None,
            None,
            &[],
            &[],
            None,
            false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("at or above Medium"));

        // 4. `--no-config` ignores `.tokentrimmer/inspect.toml` (so `legacy.py` and `model-deprecated` appear).
        let no_cfg_out = tmp.path().join("out-nocfg.compact");
        run_inspect(
            ScanScope::default(),
            &paths,
            Some("none"),
            Some(no_cfg_out.to_str().unwrap()),
            Some("compact"),
            false,
            false,
            None,
            None,
            None,
            None,
            &[],
            &[],
            None,
            true,
        )
        .unwrap();
        let no_cfg = std::fs::read_to_string(&no_cfg_out).unwrap();
        assert!(no_cfg.contains("legacy.py"), "no_cfg = {no_cfg}");
        assert!(no_cfg.contains("model-deprecated"), "no_cfg = {no_cfg}");

        // 5. CLI flags `--config` and `--no-config` parse and conflict properly.
        let cfg_raw: Vec<String> = ["tt-inspect", ".", "--config", "custom.toml"]
            .into_iter()
            .map(String::from)
            .collect();
        let parsed = Args::try_parse_from(normalize_inspect_argv(cfg_raw)).unwrap();
        assert_eq!(parsed.config, Some(PathBuf::from("custom.toml")));
        assert!(!parsed.no_config);

        let conflict_raw: Vec<String> =
            ["tt-inspect", ".", "--config", "custom.toml", "--no-config"]
                .into_iter()
                .map(String::from)
                .collect();
        assert!(Args::try_parse_from(normalize_inspect_argv(conflict_raw)).is_err());
    }
}
