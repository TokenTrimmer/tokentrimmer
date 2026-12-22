//! `tt` — TokenTrimmer CLI.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};

mod audit;
mod gateway_budgets;
use audit::AuditAction;
mod repo_context;

use tt_cli::eval_shadow::EvalAction;

/// Grouped command reference shown at the bottom of `tt --help`.
///
/// clap 4 has no native way to sort flat subcommands into multiple help
/// headings (only `next_help_heading`, which scopes to an item's own args), so
/// the logical grouping is presented here while the auto-generated `Commands:`
/// list keeps each command's one-line description.
const COMMAND_GROUPS: &str = "\
Command groups:
  Run             gateway, proxy, chat, agent, harness, code, embed, models, capabilities, batch
  Optimize        inspect, plan, route, recipes, advise, workflow, ci-comment
  Prove           audit, verify-receipt
  Account         login, logout, whoami, connect
  MCP & tooling   mcp, init, retrieval, context

Run `tt <command> --help` for details on any command.";

#[derive(Parser)]
#[command(name = "tt")]
#[command(
    about = "TokenTrimmer CLI — run traffic (gateway/proxy/chat/agent/embed/batch), optimize cost (inspect/plan/route/recipes/advise), prove savings (audit/verify), manage your account (login/connect), and MCP tooling.",
    after_help = COMMAND_GROUPS,
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
    /// Disable colored output.
    #[arg(long, global = true)]
    no_color: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Run the Gateway proxy server.
    Gateway {
        /// Apply DB migrations and exit (no server). Explicit, gated migration
        /// step for the deploy pipeline; exits non-zero on failure.
        #[arg(long)]
        migrate_only: bool,
    },
    /// Scan a codebase for token-waste patterns, run `tt inspect init` to
    /// scaffold configs/CI workflows, or run `tt inspect lsp` for real-time IDE
    /// diagnostics and Quick Fixes over stdio.
    Inspect {
        /// Path to scan (rule mode), `init` to scaffold `.tokentrimmer/inspect.toml`,
        /// `.tokentrimmer/budgets.toml`, and GitHub Actions workflow, `lsp` to start
        /// the real-time IDE language server over stdio, or path to scope the diff
        /// to (`--cost-diff` mode). Defaults to `.` when omitted.
        #[arg(default_value = ".")]
        path: String,
        /// Fail the process if any finding meets or exceeds this severity
        /// (`critical` | `high` | `medium` | `low` | `none`; defaults to
        /// `.tokentrimmer/inspect.toml` or `high`).
        #[arg(long)]
        fail_on: Option<String>,
        /// Output destination. Omitted or "-" writes to stdout.
        /// A path ending in ".json" writes JSON, ".sarif" writes SARIF,
        /// ".html"/".htm" writes HTML, ".svg" writes SVG; any other path
        /// writes markdown. An explicit `--format` overrides this.
        #[arg(long)]
        output: Option<String>,
        /// Output format for rule findings: `md` / `markdown` (default), `json`,
        /// `sarif` (SARIF 2.1.0), `html`, `badge` (Shields.io endpoint JSON),
        /// `svg`, `github` / `gha` (GitHub Actions annotations), or `compact`.
        /// When set, overrides the format inferred from `--output`.
        /// Ignored in `--cost-diff` / `--suggest-plan` mode.
        #[arg(long)]
        format: Option<String>,
        /// Explicit path to a `.tokentrimmer/inspect.toml` config file
        /// (overrides automatic upward discovery).
        #[arg(
            long,
            value_name = "PATH",
            conflicts_with_all = ["no_config", "cost_diff", "suggest_plan", "list_rules", "explain"]
        )]
        config: Option<std::path::PathBuf>,
        /// Disable loading `.tokentrimmer/inspect.toml` (ignores any discovered
        /// repository config file).
        #[arg(
            long,
            conflicts_with_all = ["config", "cost_diff", "suggest_plan", "list_rules", "explain"]
        )]
        no_config: bool,
        /// Cost-diff mode: instead of running rules, estimate the projected
        /// per-call cost change of LLM model ids added/removed in `git diff
        /// <base> -- <path>`. Reuses the pricing catalog; no cloud dependency.
        #[arg(long)]
        cost_diff: bool,
        /// Base git ref to diff against in `--cost-diff` mode.
        #[arg(long, default_value = "HEAD")]
        base: String,
        /// In `--cost-diff` mode, exit non-zero when a net cost increase is projected.
        #[arg(long)]
        fail_on_cost_increase: bool,
        /// In `--cost-diff` mode, a `.tokentrimmer/budgets.toml` declaring
        /// per-glob `max_call_usd` ceilings + a global `max_pr_delta_usd` cap.
        /// When set, the diff also fails (non-zero exit) on any budget
        /// violation. A missing/malformed file is a hard error (money gate).
        #[arg(long, value_name = "PATH")]
        budget_file: Option<std::path::PathBuf>,
        /// In `--cost-diff` mode, override representative input tokens per call.
        #[arg(long, value_name = "N", value_parser = parse_positive_count)]
        input_tokens: Option<u32>,
        /// In `--cost-diff` mode, override representative output tokens per call.
        #[arg(long, value_name = "N", value_parser = parse_positive_count)]
        output_tokens: Option<u32>,
        /// In `--cost-diff` mode, override number of turns per projected session (`>= 1`).
        #[arg(long, value_name = "N", value_parser = parse_positive_count)]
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
            default_missing_value = tt_inspect_cli::baseline::DEFAULT_BASELINE_PATH,
            conflicts_with_all = ["cost_diff", "suggest_plan", "baseline", "fix", "fix_dry_run"]
        )]
        write_baseline: Option<std::path::PathBuf>,
        /// Suppress findings already present in a baseline snapshot (ratchet mode);
        /// fails closed if the file is missing, unreadable, or invalid.
        #[arg(
            long,
            value_name = "PATH",
            conflicts_with_all = ["cost_diff", "suggest_plan", "write_baseline"]
        )]
        baseline: Option<std::path::PathBuf>,
        /// Suggest-plan mode: scan `path` for model strings, generate cheaper-model
        /// route suggestions via the preview engine, and emit a skeleton
        /// `PlanInput` JSON with `proposed_routes` pre-filled.
        ///
        /// The output can be fed straight into `tt plan --input <file>` after
        /// filling in `org_id`, `requests`, and the replay window.
        /// Pairs with `--output` to write to a file instead of stdout.
        #[arg(long, conflicts_with_all = ["cost_diff"])]
        suggest_plan: bool,
        /// With --suggest-plan: pull a real `request_logs` telemetry window
        /// from the gateway's Postgres (DATABASE_URL) into the emitted
        /// PlanInput's `requests`, making the file immediately runnable.
        #[arg(long, requires = "suggest_plan")]
        from_db: bool,
        /// With --from-db: the org UUID to pull. If omitted, auto-detected when
        /// the window has exactly one org (errors if ambiguous).
        #[arg(long, requires = "from_db")]
        org: Option<String>,
        /// With --from-db: telemetry window size in days.
        #[arg(long, default_value_t = 7)]
        window_days: i64,
        /// Apply deterministic, AST-verified autofixes in place, then re-scan
        /// and report applied vs remaining findings.
        #[arg(long, conflicts_with_all = ["cost_diff", "suggest_plan"])]
        fix: bool,
        /// Preview deterministic autofixes as a unified diff (or as SARIF 2.1.0
        /// `result.fixes` with `--format sarif`) without modifying any files on disk.
        #[arg(long, conflicts_with_all = ["cost_diff", "suggest_plan"])]
        fix_dry_run: bool,
        /// Opt-in token ceiling used with `--fix` / `--fix-dry-run` to also autofix
        /// `output-no-max-tokens` (`max_tokens` for Anthropic, `max_output_tokens`
        /// for OpenAI Responses, `max_completion_tokens` for OpenAI Chat Completions).
        #[arg(
            long,
            value_name = "N",
            value_parser = parse_positive_u32,
            conflicts_with_all = ["cost_diff", "suggest_plan"]
        )]
        default_max_tokens: Option<u32>,
        /// Incremental git-diff mode: scan only files touched relative to `<REF>`
        /// and keep only findings on added/modified lines (`git diff -U0`).
        #[arg(
            long,
            value_name = "REF",
            conflicts_with_all = ["cost_diff", "suggest_plan", "changed_files_only", "staged"]
        )]
        changed_only: Option<String>,
        /// Incremental git-diff mode: scan only files added/copied/modified/renamed
        /// relative to `<REF>`, keeping all findings in those touched files.
        #[arg(
            long,
            value_name = "REF",
            conflicts_with_all = ["cost_diff", "suggest_plan", "changed_only", "staged"]
        )]
        changed_files_only: Option<String>,
        /// Incremental git-diff mode for pre-commit: scan only staged files and
        /// keep only findings on staged added/modified lines (`git diff --cached -U0`).
        #[arg(
            long,
            conflicts_with_all = ["cost_diff", "suggest_plan", "changed_only", "changed_files_only"]
        )]
        staged: bool,
        /// Restrict scanning and `--fix` to these comma-separated rule IDs
        /// (may be repeated; fails closed on unknown rule IDs).
        #[arg(
            long,
            value_name = "RULE_ID[,...]",
            value_delimiter = ',',
            conflicts_with_all = ["cost_diff", "suggest_plan", "list_rules", "explain"]
        )]
        only: Vec<String>,
        /// Exclude these comma-separated rule IDs from scanning and `--fix`
        /// (may be repeated; fails closed on unknown rule IDs).
        #[arg(
            long,
            value_name = "RULE_ID[,...]",
            value_delimiter = ',',
            conflicts_with_all = ["cost_diff", "suggest_plan", "list_rules", "explain"]
        )]
        exclude: Vec<String>,
        /// Also run the experimental rules. They cover more patterns, and many of
        /// their findings are suggestions rather than problems.
        #[arg(long, conflicts_with_all = ["cost_diff", "suggest_plan", "list_rules", "explain"])]
        experimental: bool,
        /// Also scan test files, which are skipped by default.
        #[arg(long, conflicts_with_all = ["cost_diff", "suggest_plan", "list_rules", "explain"])]
        include_tests: bool,
        /// List all shipped Tier-1 rules offline (`--format table|markdown|json`) and exit 0.
        #[arg(
            long,
            conflicts_with_all = [
                "cost_diff",
                "suggest_plan",
                "fix",
                "fix_dry_run",
                "write_baseline",
                "baseline",
                "changed_only",
                "changed_files_only",
                "staged",
                "explain"
            ]
        )]
        list_rules: bool,
        /// With `--list-rules`, show only rules with deterministic `--fix` patches.
        #[arg(long, requires = "list_rules")]
        autofix_only: bool,
        /// With `--list-rules`, filter by rule category (e.g. "Prompt Cache", "Agent Loops").
        #[arg(long, value_name = "CATEGORY", requires = "list_rules")]
        category: Option<String>,
        /// Print a plain-English offline explainer card for a single Tier-1 rule ID and exit 0.
        #[arg(
            long,
            value_name = "RULE_ID",
            conflicts_with_all = [
                "cost_diff",
                "suggest_plan",
                "fix",
                "fix_dry_run",
                "write_baseline",
                "baseline",
                "changed_only",
                "changed_files_only",
                "staged",
                "list_rules"
            ]
        )]
        explain: Option<String>,
    },
    /// Replay historical telemetry against a proposed config and project
    /// cost/savings/cache-hit-rate impact with bootstrap confidence intervals.
    ///
    /// v1 reads a serialized [`tt_plan_core::PlanInput`] from a JSON file —
    /// in production the request log + proposed config come from Postgres,
    /// but for offline analysis and CI gates the JSON file path is the
    /// universal interface.
    Plan {
        /// Path to a JSON file containing a serialized PlanInput.
        ///
        /// Use `--example` to dump a minimal example to stdout for editing.
        #[arg(long, conflicts_with = "example")]
        input: Option<String>,

        /// Output destination. Omitted or "-" writes a text summary to stdout.
        /// A path ending in ".json" writes the full PlanResult as JSON.
        #[arg(long)]
        output: Option<String>,

        /// Print an example PlanInput skeleton to stdout (no replay performed).
        #[arg(long)]
        example: bool,

        /// Apply the projected routes to the gateway's Postgres `routes` table
        /// (requires DATABASE_URL) and record a signed `plan.applied` entry to
        /// `.claude/AUDIT-CHAIN.jsonl`. Dry-runs + prompts for confirmation
        /// unless `--yes`. The gateway picks the routes up on its next refresh.
        #[arg(long, conflicts_with = "example")]
        apply: bool,

        /// With --apply: skip the interactive confirmation prompt (for CI /
        /// automation). Ignored without --apply.
        #[arg(long)]
        yes: bool,

        /// Also write a portable, offline-reproducible savings bundle to this
        /// path. The bundle captures the exact replay input (historical rows,
        /// proposed routes, the RNG seed, and the catalog/pricing snapshot), the
        /// expected outputs, and any embedded attestation, so anyone can
        /// re-derive this plan's savings bit-for-bit with
        /// `tt verify-bundle <path>`.
        #[arg(long, conflicts_with = "example")]
        emit_bundle: Option<String>,

        /// With --emit-bundle: embed a signed attestation reference from this
        /// `AUDIT-CHAIN.jsonl` export (the file `tt plan --apply` writes). Its
        /// Ed25519 signatures are then checked offline by `tt verify-bundle`.
        #[arg(long, requires = "emit_bundle")]
        attestation: Option<String>,
    },
    /// Verify a portable savings bundle OFFLINE: re-run the deterministic plan
    /// replay from the captured input+seed+pricing, assert the reproduced
    /// savings match the recorded outputs bit-for-bit, and check any embedded
    /// attestation signature. Prints PASS/FAIL and exits non-zero on mismatch.
    VerifyBundle {
        /// Path to a bundle JSON produced by `tt plan --emit-bundle`.
        path: String,
    },
    /// Verify a TokenTrimmer VCR, L2, WFR, or ARR receipt OFFLINE against a
    /// verifying-key hex supplied out-of-band. Prints PASS/FAIL + the signed
    /// fields and exits non-zero on tampering, a wrong key, or unknown version.
    VerifyReceipt {
        /// Path to a JSON receipt produced by a TokenTrimmer receipt mint.
        #[arg(long, value_name = "PATH")]
        receipt: String,
        /// Hex-encoded 32-byte Ed25519 verifying (public) key, supplied
        /// out-of-band (NOT the embedded `verifying_key_hex` — the stronger
        /// trust model: the customer pins the key they trust).
        #[arg(long, value_name = "HEX")]
        key_hex: String,
    },
    /// Audit log helpers.
    Audit {
        #[command(subcommand)]
        action: AuditAction,
    },
    /// Export helpers (offline artifact materialization).
    Export {
        #[command(subcommand)]
        action: tt_cli::compress_corpus::ExportAction,
    },
    /// Offline shadow-log → recall-vs-deterministic eval (P2c). Reads the
    /// structured tt::compress::shadow JSONL + the quality_verdicts, joins by
    /// trace_id, and reports the positive recall bar over deterministic (the P2d
    /// promotion gate).
    Eval {
        #[command(subcommand)]
        action: EvalAction,
    },
    /// Run the MCP server (stdio transport by default).
    ///
    /// `--transport http` serves the current MCP Streamable HTTP transport on a
    /// single `/mcp` endpoint; `--transport sse` is the deprecated HTTP+SSE
    /// transport, retained only for older clients.
    Mcp {
        /// Transport: `stdio` (default), `http` (Streamable HTTP), or `sse` (deprecated).
        #[arg(long, default_value = "stdio")]
        transport: String,
        #[arg(long)]
        tt_api_key: Option<String>,
        #[arg(long)]
        tt_api_base: Option<String>,
        /// Port to bind when using --transport http or sse (default 31416).
        #[arg(long, default_value_t = 31416)]
        sse_port: u16,
        /// Enable the mutating write tools (`add_route`, `apply_plan`). OFF by
        /// default — without this flag the server is read-only and the write
        /// tools are absent from `tools/list`. Requires DATABASE_URL so the
        /// operator key can be verified and org-bound at boot; refuses to
        /// start otherwise (fail closed).
        #[arg(long)]
        allow_write: bool,
        /// Operator query-offload config (TOML registering dataset aliases
        /// for `run_query`/`list_datasets`). The config file IS the opt-in:
        /// without it the query tools are never registered; a supplied but
        /// unreadable/invalid config refuses to start (fail closed).
        #[arg(long, env = "TT_MCP_QUERY_CONFIG")]
        query_config: Option<PathBuf>,
        /// Force zero-API-key local offline mode (runs local inspection,
        /// prompt-cache diagnostics/autofix, cost preview, routing advisor,
        /// and local session-log health without contacting the hosted gateway).
        #[arg(long)]
        local_only: bool,
        /// Optional action. With no action (the default), `tt mcp` runs the MCP
        /// server as before — this keeps `tt mcp --transport http …` working.
        /// `tt mcp install` autowires an MCP client's config instead.
        #[command(subcommand)]
        action: Option<McpAction>,
    },
    /// Store a key locally: open the dashboard and paste one, or pass --token <KEY>.
    Login {
        /// The tt_live_/tt_test_ key. Use `-` to read it from stdin.
        #[arg(long)]
        token: Option<String>,
        /// Persist a gateway base URL alongside the key.
        #[arg(long)]
        base_url: Option<String>,
        /// Don't open a browser; just print the URL to visit (headless/SSH).
        #[arg(long)]
        no_browser: bool,
    },
    /// Remove the locally stored API key (does not revoke it server-side).
    Logout,
    /// Show the resolved API key (masked), its source, and the gateway base URL.
    /// Local state is unverified unless `--check` succeeds for a live key.
    Whoami {
        /// Verify a tt_live_* key with authenticated GET /v1/capabilities.
        #[arg(long)]
        check: bool,
    },
    /// Diagnose the setup: base-URL reachability, key validity, gateway vs CLI version, MCP config.
    Doctor,
    /// Emit a ready-to-paste code snippet using your stored key + gateway base URL.
    Connect {
        /// Output language / format.
        #[arg(long, value_enum, default_value = "curl")]
        lang: tt_cli::account::ConnectLang,
        /// Print the full API key in the snippet (default: masked).
        #[arg(long)]
        reveal: bool,
    },
    /// Interactive chat through the gateway (streams responses + shows savings).
    Chat {
        /// Model to request (the gateway may route it). Default: gpt-4o-mini.
        #[arg(long)]
        model: Option<String>,
        /// Optional system prompt for the conversation.
        #[arg(long)]
        system: Option<String>,
        /// Resume a saved session by name (see /sessions).
        #[arg(long)]
        resume: Option<String>,
        /// Enable tool-calling from the start (find_route_for, preview_cost, inspect_diff).
        #[arg(long)]
        tools: bool,
        /// Token budget for context management (default: the per-model window).
        #[arg(long)]
        max_context: Option<u32>,
        /// Disable lossless tool-result/arg trimming in the /tools loop.
        #[arg(long)]
        no_tool_trim: bool,
        /// Enable cache-aware compaction: fold old turns into a frozen summary
        /// every K turns. Off by default — the summary is a paid model call.
        #[arg(long)]
        compact: bool,
        /// Compact every K successful turns (min 2 — K=1 would bust the
        /// provider cache every turn; default 8).
        #[arg(long, default_value_t = 8)]
        compact_every: u32,
        /// Model for the compaction summary call (default: gpt-4o-mini).
        #[arg(long)]
        compact_model: Option<String>,
        /// Drive each turn through the server-side agent loop (POST /v1/agent/runs)
        /// so TT's own levers run — mechanical mid-loop down-routing, judge-gated
        /// summarize, budget cap. Off by default (opt-in).
        #[arg(long)]
        server_loop: bool,
        #[arg(long, global = true)]
        tt_api_key: Option<String>,
        #[arg(long, global = true)]
        tt_api_base: Option<String>,
    },
    /// List the gateway's model catalog (context windows, capabilities, pricing).
    Models {
        #[arg(long)]
        tt_api_key: Option<String>,
        #[arg(long)]
        tt_api_base: Option<String>,
    },
    /// Show one authenticated gateway process's bounded runtime capability snapshot.
    ///
    /// This is advisory evidence for that responding process only. It does not
    /// prove fleet consistency, provider/model/credential readiness, later
    /// request success, route activation, or execution.
    Capabilities {
        /// Print the normalized bounded snapshot as JSON.
        #[arg(long)]
        json: bool,
        #[arg(long)]
        tt_api_key: Option<String>,
        #[arg(long)]
        tt_api_base: Option<String>,
    },
    /// Distill a local document/image to text (Document Lane D3, client-side).
    /// Reuses the same in-process extraction the gateway's sidecar runs, so the
    /// client + the gateway agree byte-for-byte. Prints the distilled text; --json
    /// prints the full spans/pages/engine response.
    Docprep {
        /// Path to the document (pdf) or image (png/jpg/gif/webp/bmp/tiff) to distill.
        path: PathBuf,
        /// Print the full ExtractResponse JSON (spans + fidelity + pages + engine).
        #[arg(long)]
        json: bool,
    },
    /// Embed text via the gateway and print a cost summary (or --json vectors).
    Embed {
        /// Text to embed. One arg → single; many → a batch. Omit to read stdin.
        input: Vec<String>,
        /// Embedding model (default: text-embedding-3-small).
        #[arg(long)]
        model: Option<String>,
        /// Reduce output dimensions (Matryoshka models).
        #[arg(long)]
        dimensions: Option<u32>,
        /// Wire encoding format (e.g. "float" or "base64").
        #[arg(long)]
        encoding_format: Option<String>,
        /// Reject (402) if the estimated cost exceeds this many USD.
        #[arg(long)]
        cost_limit: Option<f64>,
        /// Print the full EmbeddingsResponse JSON to stdout (summary → stderr).
        #[arg(long)]
        json: bool,
        #[arg(long)]
        tt_api_key: Option<String>,
        #[arg(long)]
        tt_api_base: Option<String>,
    },
    /// AI cost/routing advisor: scan a repo + recommend optimizations (read-only).
    Advise {
        /// Repo path to scan (default: current directory).
        path: Option<String>,
        /// Describe what the app does (adds context for the advisor).
        #[arg(long)]
        describe: Option<String>,
        /// Advisor model (default: gpt-4o-mini).
        #[arg(long)]
        model: Option<String>,
        /// Run the advisor through the server-side agent loop (POST /v1/agent/runs)
        /// so the gateway executes the advisor tools server-side and TT's own
        /// levers run. Off by default (opt-in).
        #[arg(long)]
        server_loop: bool,
        #[arg(long)]
        tt_api_key: Option<String>,
        #[arg(long)]
        tt_api_base: Option<String>,
    },
    /// Generate a GitHub PR cost-&-waste audit comment from the local diff
    /// and Tier-1 findings (local-only; CI pipes the markdown into a PR comment).
    CiComment {
        /// Path to scope the diff + findings scan to.
        #[arg(long, default_value = ".")]
        path: String,
        /// Base git ref to diff the working tree against.
        #[arg(long, default_value = "HEAD")]
        base: String,
        /// Assumed monthly call volume for the projections.
        #[arg(long = "monthly-calls", default_value_t = 50_000)]
        monthly_calls: u64,
        /// Exit non-zero when the projected monthly increase exceeds this USD amount.
        #[arg(long = "max-increase")]
        max_increase: Option<f64>,
    },
    /// Install TokenTrimmer best-practices into the current repo.
    Init {
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        language: Option<String>,
        #[arg(long)]
        framework: Option<String>,
        #[arg(long)]
        interactive: bool,
        #[arg(long)]
        upgrade: bool,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        diff: bool,
        #[arg(long)]
        skip_baseline: bool,
        #[arg(long)]
        skip_hooks: bool,
        #[arg(long)]
        skip_workflows: bool,
        #[arg(long)]
        dry_run: bool,
        /// Tailor the generated config with an AI pass over the repo (needs an API key).
        #[arg(long)]
        ai: bool,
        /// Model for the --ai pass (default: gpt-4o-mini).
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        tt_api_key: Option<String>,
        #[arg(long)]
        tt_api_base: Option<String>,
    },
    /// RAG corpus management. EXPERIMENTAL: in-process only, not persisted.
    Retrieval {
        #[command(subcommand)]
        action: RetrievalAction,
    },
    /// Run a local OpenAI/Anthropic/Gemini-compatible proxy on port 31415 (or
    /// summarize local session logs with `tt proxy report`).
    Proxy {
        #[arg(long, default_value_t = 31415)]
        port: u16,
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,
        /// Select the upstream and credential contract. Use `--help` for the
        /// generated per-mode identity and feature reference.
        #[arg(long, value_enum, default_value_t = tt_cli::proxy::config::Mode::Gateway)]
        mode: tt_cli::proxy::config::Mode,
        #[arg(long)]
        tt_api_key: Option<String>,
        #[arg(long)]
        tt_api_base: Option<String>,
        /// Override the upstream Google Gemini base URL for `/v1beta/models/*`
        /// traffic (default: `https://generativelanguage.googleapis.com`).
        #[arg(long, env = "TT_PROXY_UPSTREAM_GEMINI")]
        upstream_gemini: Option<String>,
        #[arg(long)]
        no_tui: bool,
        #[arg(long)]
        no_preview: bool,
        #[arg(long)]
        session_log: Option<String>,
        /// Optional session spend ceiling in USD. Renders a live budget meter
        /// and 80%/100% warnings; pair with `--enforce-session-budget` to block
        /// further requests locally once reached.
        #[arg(long, value_name = "USD")]
        session_budget_usd: Option<f64>,
        /// Reject new `/v1/messages`, `/v1/chat/completions`, `/v1/responses`,
        /// and `/v1beta/models/*` calls locally with HTTP 402 once cumulative
        /// session spend meets or exceeds `--session-budget-usd` (before
        /// forwarding upstream).
        #[arg(long, requires = "session_budget_usd")]
        enforce_session_budget: bool,
        /// Show a compact, redacted prefix-diff snippet beneath the live HUD
        /// when prompt-cache thrashing or an unexpected cache miss occurs.
        /// Never written to session JSONL logs.
        #[arg(long)]
        show_prefix_diff: bool,
        /// Opt-in prompt-cache stabilizer: stably sort `tools[]` and
        /// canonicalize nested tool schema keys on `/v1/messages`,
        /// `/v1/chat/completions`, and `/v1/responses` before forwarding
        /// upstream (default: off, byte-identical passthrough).
        #[arg(long)]
        canonicalize_tools: bool,
        /// Optional dedicated JSONL path to mirror each strictly value-free
        /// proxy request log line (zero prompt/response bodies ever written).
        #[arg(long, value_name = "PATH")]
        trace_out: Option<PathBuf>,
        /// Optional proxy subcommand (e.g. `tt proxy run`, `tt proxy analyze`, `tt proxy report`).
        /// With no action, runs the local proxy listener.
        #[command(subcommand)]
        action: Option<ProxyAction>,
    },
    /// Manage routing rules via the hosted gateway (requires `tt login`).
    Route {
        #[command(subcommand)]
        action: RouteAction,
        /// Override the API key (else V0 resolution: env / ~/.tokentrimmer).
        #[arg(long, global = true)]
        tt_api_key: Option<String>,
        /// Override the gateway base URL.
        #[arg(long, global = true)]
        tt_api_base: Option<String>,
    },
    /// Curated savings recipes — list, inspect, and apply ready-made route-sets.
    Recipes {
        #[command(subcommand)]
        action: RecipesAction,
        /// Override the API key (else V0 resolution: env / ~/.tokentrimmer).
        #[arg(long, global = true)]
        tt_api_key: Option<String>,
        /// Override the gateway base URL.
        #[arg(long, global = true)]
        tt_api_base: Option<String>,
    },
    /// Preload the most relevant repo files for a coding task.
    Context {
        /// Task description in plain English.
        #[arg(long)]
        task: String,
        /// Repo path to index (default: current dir).
        #[arg(default_value = ".")]
        path: String,
        /// Output format: json | md.
        #[arg(long, default_value = "md")]
        format: String,
        /// Max files to describe.
        #[arg(long, default_value_t = 12)]
        max_files: usize,
        /// Token cap for inlined file content.
        #[arg(long, default_value_t = 6000)]
        token_budget: u32,
    },
    /// Drive the gateway's server-side agent loop (POST /v1/agent/runs).
    Agent {
        #[command(subcommand)]
        action: AgentAction,
        /// Override the API key (else V0 resolution: env / ~/.tokentrimmer).
        #[arg(long, global = true)]
        tt_api_key: Option<String>,
        /// Override the gateway base URL.
        #[arg(long, global = true)]
        tt_api_base: Option<String>,
    },
    /// Run a policy-bound local coding agent through an official vendor SDK.
    Code {
        #[command(subcommand)]
        action: CodeAction,
    },
    /// Run the native, cost-governed coding agent harness with optional Fusion multi-model synthesis.
    Harness {
        /// The coding task or prompt to execute.
        prompt: String,
        /// Target repository checkout directory (defaults to current directory).
        #[arg(long, default_value = ".")]
        repository: std::path::PathBuf,
        /// Primary model to request (defaults to claude-sonnet-5).
        #[arg(long)]
        model: Option<String>,
        /// Token budget for the ranked repository context pack (defaults to 4000).
        #[arg(long = "context-tokens")]
        context_tokens: Option<u32>,
        /// Maximum agent turns allowed.
        #[arg(long)]
        max_turns: Option<u32>,
        /// Maximum total USD budget for the run.
        #[arg(long = "max-cost")]
        max_cost: Option<f64>,
        /// Cost attribution tag.
        #[arg(long)]
        tag: Option<String>,
        /// Enable Fusion multi-model synthesis.
        #[arg(long)]
        fusion: bool,
        /// Fusion arbitration strategy: synthesize, best-of-n, or majority.
        #[arg(long)]
        strategy: Option<String>,
        /// Fusion member models (comma-separated or multiple flags).
        #[arg(long, value_delimiter = ',')]
        members: Vec<String>,
        /// Arbiter model for Fusion synthesis.
        #[arg(long)]
        arbiter: Option<String>,
        /// Minimum required quorum of successful member legs.
        #[arg(long)]
        quorum: Option<usize>,
        /// Override the API key.
        #[arg(long, global = true)]
        tt_api_key: Option<String>,
        /// Override the gateway base URL.
        #[arg(long, global = true)]
        tt_api_base: Option<String>,
    },
    /// Async Batch Lane: submit a JSONL file, list/get/cancel batches, download results.
    Batch {
        #[command(subcommand)]
        action: tt_cli::batch::BatchAction,
        /// Override the API key (else V0 resolution: env / ~/.tokentrimmer).
        #[arg(long, global = true)]
        tt_api_key: Option<String>,
        /// Override the gateway base URL.
        #[arg(long, global = true)]
        tt_api_base: Option<String>,
    },
    /// Workflow tools: offline validate, cost-estimate, and cost-diff.
    Workflow {
        #[command(subcommand)]
        action: WorkflowAction,
    },
    /// Generate shell completions for `tt` (bash/zsh/fish/powershell/elvish) to stdout.
    ///
    /// Hidden from `--help`; example: `tt completions zsh > _tt`.
    #[command(hide = true)]
    Completions {
        /// Shell to generate a completion script for.
        shell: clap_complete::Shell,
    },
    /// Render a `tt` man page (roff) to stdout. Hidden; e.g. `tt man > tt.1`.
    #[command(hide = true)]
    Man,
}

#[derive(Subcommand)]
enum WorkflowAction {
    /// Validate a WorkflowDefinition JSON offline, project its cost, and optionally
    /// diff against a prior estimate baseline.
    ///
    /// All structurally-valid pinned models are accepted offline (no registry call).
    /// `ModelSelection::Auto` is always rejected — pin a model or a route_ref instead.
    Check {
        /// Path to the WorkflowDefinition JSON file to check.
        file: PathBuf,
        /// JSON string substituted for `{{input}}` in node prompts during estimation.
        #[arg(long)]
        inputs: Option<String>,
        /// Path to a prior WorkflowEstimate JSON (written by a previous `--output` run).
        /// When set, prints a per-node cost diff and a net delta.
        #[arg(long)]
        baseline: Option<PathBuf>,
        /// Exit non-zero when the current projected cost exceeds the baseline.
        /// Requires `--baseline`.
        #[arg(long, requires = "baseline")]
        fail_on_cost_increase: bool,
        /// Write the WorkflowEstimate JSON to this path (a baseline dump for
        /// future `--baseline` comparisons).
        #[arg(long)]
        output: Option<String>,
    },
}

#[derive(Subcommand)]
enum ProxyAction {
    /// Summarize local coding-agent spend and prompt-cache analytics from
    /// `~/.tokentrimmer/sessions/YYYY-MM-DD.jsonl`.
    Report {
        /// Trailing UTC days to aggregate (clamped to 1..=365, default 7).
        #[arg(long, default_value_t = tt_cli::proxy::report::DEFAULT_REPORT_DAYS)]
        days: u32,
        /// Shortcut for `--days 1` (today's UTC session log only).
        #[arg(long)]
        today: bool,
        /// Output format: `table` (default), `markdown`, `json`, or `html`.
        #[arg(long, value_enum, default_value_t = tt_cli::proxy::report::ReportFormat::Table)]
        format: tt_cli::proxy::report::ReportFormat,
        /// Write the rendered report to a file instead of stdout (useful with `--format html`).
        #[arg(long, short = 'o', value_name = "PATH")]
        output: Option<PathBuf>,
        /// Override the session log directory (default: `~/.tokentrimmer/sessions`).
        #[arg(long, value_name = "DIR")]
        session_log: Option<PathBuf>,
    },
    /// Query a running local `tt proxy` loopback instance (`GET /__tt/status`)
    /// and print a compact statusline (for Claude Code, tmux, Starship) or JSON.
    Status {
        /// Loopback port of the running `tt proxy` instance (default: 31415).
        #[arg(long, default_value_t = tt_cli::proxy::status::DEFAULT_STATUS_PORT)]
        port: u16,
        /// Loopback host of the running `tt proxy` instance (default: 127.0.0.1).
        #[arg(long, default_value = tt_cli::proxy::status::DEFAULT_STATUS_HOST)]
        host: String,
        /// Output format: `statusline` (default) or `json`.
        #[arg(long, value_enum, default_value_t = tt_cli::proxy::status::StatusFormat::Statusline)]
        format: tt_cli::proxy::status::StatusFormat,
    },
    /// Print copy/eval-ready shell exports pointing Anthropic, OpenAI, and
    /// Gemini CLI clients at a loopback `tt proxy` instance.
    Env {
        /// Target shell syntax (`sh`, `bash`, `zsh`, `fish`, `powershell`, `cmd`).
        #[arg(long, value_enum, default_value_t = tt_cli::proxy::env::EnvShell::Sh)]
        shell: tt_cli::proxy::env::EnvShell,
        /// Loopback port of the running `tt proxy` instance (default: 31415).
        #[arg(long, default_value_t = tt_cli::proxy::env::DEFAULT_ENV_PORT)]
        port: u16,
        /// Loopback host of the running `tt proxy` instance (default: 127.0.0.1).
        #[arg(long, default_value = tt_cli::proxy::env::DEFAULT_ENV_HOST)]
        host: String,
        /// Print unset commands to clear the proxy environment variables.
        #[arg(long)]
        unset: bool,
    },
    /// Run a command inside a one-shot ephemeral loopback proxy session
    /// (binds `127.0.0.1:0` by default, scopes provider base URLs to the child,
    /// prints an end-of-session spend/cache summary to stderr, and exits with
    /// the child's exact exit code).
    Run {
        /// Optional session spend ceiling in USD.
        #[arg(long, alias = "session-budget-usd", value_name = "USD")]
        budget: Option<f64>,
        /// Reject new LLM calls locally with HTTP 402 once cumulative session
        /// spend meets or exceeds `--budget`.
        #[arg(long, alias = "enforce-session-budget", requires = "budget")]
        enforce_budget: bool,
        /// Upstream and credential contract (`bypass`, `gateway`, `hybrid`).
        /// Defaults to `bypass` when no `TT_API_KEY` / login token is present,
        /// or `gateway` when configured.
        #[arg(long, value_enum)]
        mode: Option<tt_cli::proxy::config::Mode>,
        /// Show redacted prefix-diff details beneath the end-of-session stderr
        /// summary when prompt-cache thrashing occurs.
        #[arg(long)]
        show_prefix_diff: bool,
        /// Opt-in prompt-cache stabilizer: stably sort `tools[]` and
        /// canonicalize nested tool schema keys before forwarding upstream.
        #[arg(long)]
        canonicalize_tools: bool,
        /// Loopback port to bind (default: `0` for an ephemeral free port).
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Loopback IP address to bind (default: `127.0.0.1`).
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,
        #[arg(long)]
        tt_api_key: Option<String>,
        #[arg(long)]
        tt_api_base: Option<String>,
        /// Override the upstream Google Gemini base URL for `/v1beta/models/*`.
        #[arg(long, env = "TT_PROXY_UPSTREAM_GEMINI")]
        upstream_gemini: Option<String>,
        /// Override the session log directory (default: `~/.tokentrimmer/sessions`).
        #[arg(long, value_name = "DIR")]
        session_log: Option<String>,
        /// Optional dedicated JSONL path to mirror each strictly value-free
        /// proxy request log line for this run (zero prompt/response bodies).
        #[arg(long, value_name = "PATH")]
        trace_out: Option<PathBuf>,
        /// Write a strictly value-free machine-readable JSON run summary to
        /// `<PATH>` on session exit (before propagating the child exit code).
        #[arg(long, value_name = "PATH")]
        summary_json: Option<PathBuf>,
        /// Disable best-effort gateway cost preview headers.
        #[arg(long)]
        no_preview: bool,
        /// Command and arguments to execute (`-- <COMMAND> [ARGS...]`).
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Analyze a value-free `tt proxy` JSONL trace file for spend, prompt-cache
    /// hit ratio, quadratic token growth, thrash streaks, retry loops, and
    /// plain-English root causes (with optional CI gates).
    Analyze {
        /// Path to the JSONL trace file to analyze.
        #[arg(value_name = "TRACE_PATH")]
        trace_path: PathBuf,
        /// Output format: `table` (default), `markdown`, or `json`.
        #[arg(long, value_enum, default_value_t = tt_cli::proxy::analyze::AnalyzeFormat::Table)]
        format: tt_cli::proxy::analyze::AnalyzeFormat,
        /// Exit non-zero if total trace cost exceeds this USD ceiling.
        #[arg(long, value_name = "USD")]
        max_cost_usd: Option<f64>,
        /// Exit non-zero if any prompt-cache thrash event occurred in the trace.
        #[arg(long)]
        fail_on_thrash: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum InspectInitProvider {
    Auto,
    Anthropic,
    Openai,
    Both,
}

impl From<InspectInitProvider> for tt_inspect_cli::init::ProviderChoice {
    fn from(value: InspectInitProvider) -> Self {
        match value {
            InspectInitProvider::Auto => Self::Auto,
            InspectInitProvider::Anthropic => Self::Anthropic,
            InspectInitProvider::Openai => Self::Openai,
            InspectInitProvider::Both => Self::Both,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum InspectInitVisibility {
    Private,
    Public,
}

impl From<InspectInitVisibility> for tt_inspect_cli::init::RepoVisibility {
    fn from(value: InspectInitVisibility) -> Self {
        match value {
            InspectInitVisibility::Private => Self::Private,
            InspectInitVisibility::Public => Self::Public,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "tt inspect init",
    version,
    about = "Scaffold .tokentrimmer/inspect.toml, .tokentrimmer/budgets.toml, and a least-privilege GitHub Actions workflow."
)]
struct InspectInitArgs {
    /// Target repository directory.
    #[arg(long, default_value = ".", value_name = "DIR")]
    path: PathBuf,

    /// Provider SDK hint (`auto` scans repo source files for Anthropic/OpenAI imports).
    #[arg(long, value_enum, default_value_t = InspectInitProvider::Auto)]
    provider: InspectInitProvider,

    /// Repository visibility: `private` uses PR comment findings (no GHAS required);
    /// `public` enables SARIF Code Scanning upload.
    #[arg(long, value_enum, default_value_t = InspectInitVisibility::Private)]
    visibility: InspectInitVisibility,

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

    /// Disable colored output (accepted for parity with global `--no-color`).
    #[arg(long)]
    no_color: bool,
}

impl From<&InspectInitArgs> for tt_inspect_cli::init::InitOptions {
    fn from(a: &InspectInitArgs) -> Self {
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

fn inspect_init_argv_if_requested(raw: &[String]) -> Option<Vec<String>> {
    let mut idx = 1usize;
    let mut saw_no_color = false;
    while raw.get(idx).is_some_and(|a| a == "--no-color") {
        saw_no_color = true;
        idx += 1;
    }
    if raw.get(idx).is_some_and(|a| a == "inspect") && raw.get(idx + 1).is_some_and(|a| a == "init")
    {
        let mut out = Vec::with_capacity(raw.len());
        out.push("tt inspect init".to_string());
        if saw_no_color {
            out.push("--no-color".to_string());
        }
        out.extend(raw.iter().skip(idx + 2).cloned());
        Some(out)
    } else {
        None
    }
}

#[derive(Subcommand)]
enum McpAction {
    /// Autowire an MCP client's config to launch the TokenTrimmer MCP server.
    ///
    /// Locates the client's config file per-OS (JSON or TOML), injects (or
    /// overwrites just) the `tokentrimmer` server entry carrying your resolved
    /// API key, and backs up the prior file. Merges into existing config —
    /// other servers and keys are preserved.
    Install {
        /// Which client(s) to configure.
        #[arg(long, value_enum, default_value = "claude-desktop")]
        client: McpClientArg,
        /// Show the merged config that would be written without touching any file.
        #[arg(long)]
        dry_run: bool,
        /// Print the full key in the on-screen summary / dry-run output (default: masked).
        #[arg(long)]
        reveal: bool,
        /// Write to this exact config file instead of auto-detecting per-OS.
        /// Requires exactly one `--client`.
        #[arg(long)]
        config_path: Option<PathBuf>,
        #[arg(long)]
        tt_api_key: Option<String>,
        #[arg(long)]
        tt_api_base: Option<String>,
    },
}

/// `--client` selector for `tt mcp install`. `all` expands to every client.
#[derive(clap::ValueEnum, Clone, Debug, Copy, PartialEq, Eq)]
enum McpClientArg {
    ClaudeDesktop,
    ClaudeCode,
    Cursor,
    Codex,
    #[value(alias = "vscode")]
    VsCode,
    Windsurf,
    All,
}

impl McpClientArg {
    /// Expand the selector into the concrete client set the installer patches.
    fn expand(self) -> Vec<tt_cli::mcp_install::McpClient> {
        use tt_cli::mcp_install::McpClient;
        match self {
            McpClientArg::ClaudeDesktop => vec![McpClient::ClaudeDesktop],
            McpClientArg::ClaudeCode => vec![McpClient::ClaudeCode],
            McpClientArg::Cursor => vec![McpClient::Cursor],
            McpClientArg::Codex => vec![McpClient::Codex],
            McpClientArg::VsCode => vec![McpClient::VsCode],
            McpClientArg::Windsurf => vec![McpClient::Windsurf],
            McpClientArg::All => McpClient::ALL.to_vec(),
        }
    }
}

#[derive(Subcommand)]
enum AgentAction {
    /// Run a server-side agent loop against a prompt and print the result.
    Run {
        /// The user prompt to run the agent on.
        prompt: String,
        /// Model to request (the gateway may route it). Default: gpt-4o-mini.
        #[arg(long)]
        model: Option<String>,
        /// Optional system prompt.
        #[arg(long)]
        system: Option<String>,
        /// Advertise the read-only gateway tools (find_route_for, preview_cost,
        /// inspect_diff, batch_savings) so the loop can call them server-side.
        #[arg(long)]
        tools: bool,
        /// Server-side per-run turn cap (the gateway clamps to 1..=32).
        #[arg(long)]
        max_turns: Option<u32>,
        /// Hard ceiling (USD) on the run's total served cost.
        #[arg(long = "max-cost")]
        max_cost: Option<f64>,
        /// X-TokenTrimmer-Tag cost-attribution tag.
        #[arg(long)]
        tag: Option<String>,
    },
    /// List recent agent runs for the authenticated org (newest first, up to 50).
    Runs,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CodeRunnerArg {
    CodexSdk,
    ClaudeAgentSdk,
    CodexCli,
    ClaudeCli,
}

impl From<CodeRunnerArg> for tt_cli::agent_policy::AgentRunner {
    fn from(value: CodeRunnerArg) -> Self {
        match value {
            CodeRunnerArg::CodexSdk => Self::CodexSdk,
            CodeRunnerArg::ClaudeAgentSdk => Self::ClaudeAgentSdk,
            CodeRunnerArg::CodexCli | CodeRunnerArg::ClaudeCli => Self::CliSubprocess,
        }
    }
}

#[derive(Subcommand)]
enum CodeAction {
    /// Run against an isolated repository snapshot and emit patch/cost evidence.
    Run {
        /// Coding task for the local vendor runtime.
        prompt: String,
        /// Pinned official local SDK or structured-CLI adapter.
        #[arg(long, value_enum)]
        runner: CodeRunnerArg,
        /// Exact provider-qualified model id admitted by `.tokentrimmer/agent.toml`.
        #[arg(long)]
        model: String,
        /// Repository root containing `.tokentrimmer/agent.toml`.
        #[arg(long, default_value = ".")]
        repository: PathBuf,
        /// Resume one vendor-owned local session.
        #[arg(long)]
        session_id: Option<String>,
        /// Non-secret identifier for the already-paid subscription plan.
        #[arg(long)]
        plan_reference: Option<String>,
        /// Explicit per-run marginal cash in micro-USD (normally zero in-plan).
        #[arg(long, default_value_t = 0)]
        marginal_cash_micros: u64,
        /// Optional user-configured plan allocation in micro-USD.
        #[arg(long)]
        allocated_plan_micros: Option<u64>,
        /// Override the pinned TypeScript SDK bridge.
        #[arg(long)]
        bridge_path: Option<PathBuf>,
        /// Use one supported user-installed vendor CLI instead of the bundled runtime.
        #[arg(long)]
        vendor_executable: Option<PathBuf>,
        /// Also write the complete JSON run evidence to this path.
        #[arg(long)]
        receipt: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum RetrievalAction {
    /// EXPERIMENTAL: add a doc to a corpus. By default uses an in-process
    /// store (the corpus is discarded on exit; nothing is persisted). Pass
    /// `--dsn` to persist to a Postgres + pgvector store (migration 0005),
    /// so a later `tt retrieval search --dsn ...` can see the indexed doc.
    DocAdd {
        corpus: String,
        path: String,
        #[arg(long, env = "OPENAI_API_KEY")]
        openai_key: String,
        /// Postgres DSN for the durable pgvector store. When set, chunks
        /// persist (shared across invocations); when unset, an in-process
        /// store is used (discarded on exit — EXPERIMENTAL demo only).
        #[arg(long, env = "DATABASE_URL")]
        dsn: Option<String>,
    },
    /// EXPERIMENTAL: ad-hoc search over a corpus. By default uses an in-process
    /// store (empty — a separate `doc-add` run is never visible here). Pass
    /// `--dsn` to search the Postgres + pgvector store a prior
    /// `doc-add --dsn` populated.
    Search {
        corpus: String,
        query: String,
        #[arg(long, default_value_t = 5)]
        k: usize,
        #[arg(long, env = "OPENAI_API_KEY")]
        openai_key: String,
        /// Postgres DSN for the durable pgvector store. When set, searches the
        /// persisted corpus; when unset, an empty in-process store.
        #[arg(long, env = "DATABASE_URL")]
        dsn: Option<String>,
    },
}

/// The action to take on the curated down-route catalog.
#[derive(clap::ValueEnum, Clone, Debug, Copy)]
enum CatalogAction {
    /// Create all curated down-routes (idempotent — skips already-existing routes by name).
    Enable,
    /// Remove all catalog-managed routes (never touches user-defined routes).
    Disable,
    /// Show which catalog routes are active or paused.
    Status,
}

// The `Add` variant carries every `route add` flag inline (clap can't box an
// inline struct variant's fields). This enum is parsed once at startup and never
// stored in a hot collection, so its size is immaterial — suppress the lint here
// rather than restructure the clap surface.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum RouteAction {
    /// List your routes.
    List,
    /// Show one route by id.
    Show { id: String },
    /// Delete one route by id.
    Rm { id: String },
    /// Manage the curated flagship → mini down-route catalog (opt-in, idempotent).
    Catalog {
        /// Action to perform: enable, disable, or status.
        action: CatalogAction,
    },
    /// Add a disabled route draft. Use --always <model>, or --from <m> --to <m>, or
    /// --agentic-budget alone for a modifier-only route (keeps the caller's model).
    Add {
        #[arg(long)]
        always: Option<String>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        when_has_images: bool,
        #[arg(long)]
        when_has_audio: bool,
        /// Match only requests carrying a document input part (Document Lane).
        /// UNLIKE --when-has-images, a document route may target a TEXT model.
        #[arg(long)]
        when_has_documents: bool,
        /// Match only requests tagged with this value (X-TokenTrimmer-Tag header).
        #[arg(long)]
        when_tag: Option<String>,
        /// Match only requests whose prompt contains this keyword (repeatable).
        #[arg(long)]
        when_prompt_contains: Vec<String>,
        /// Match only requests whose estimated cost (USD) exceeds this.
        #[arg(long)]
        when_cost_gt: Option<f64>,
        /// Match only requests whose estimated cost (USD) is below this.
        #[arg(long)]
        when_cost_lt: Option<f64>,
        /// Match only when the gateway's live observed p95 upstream latency for
        /// the requested model exceeds this many milliseconds. Backed by the
        /// gateway's own rolling window — does NOT fire until enough recent
        /// samples exist (cold start), so a fresh/unknown primary is never gated.
        #[arg(long)]
        when_p95_gt: Option<u32>,
        /// Reject (402) any matched request whose estimated cost exceeds this (USD).
        #[arg(long)]
        max_cost: Option<f64>,
        /// Make matched requests skip TokenTrimmer's cache entirely (privacy).
        #[arg(long)]
        disable_cache: bool,
        /// Advisory batch-eligibility marker (Batch Lane forgone-savings
        /// attribution; never applied to streaming/interactive requests).
        #[arg(long)]
        batch: bool,
        /// Opt matched (loop) traffic into the agentic context budget — the
        /// route-grained mode that brings the CLI's loop-aware levers
        /// server-side. Master switch: the --keep-recent / --elide-stale-tools
        /// / --route-mechanical-to flags below are inert unless this is set.
        /// Off by default (no-op for non-opted traffic).
        #[arg(long)]
        agentic_budget: bool,
        /// With --agentic-budget: keep the last N tool-result pairs VERBATIM
        /// (caveat C1 blast-radius bound). Default 3; must be >= 1.
        #[arg(long, default_value_t = 3)]
        keep_recent: u32,
        /// With --agentic-budget: field-drop (lossless) + summarize (lossy,
        /// judge-gated) stale tool results.
        #[arg(long)]
        elide_stale_tools: bool,
        /// With --agentic-budget: down-route mechanical sub-steps to this model
        /// in a cache-isolated subagent lane (must resolve to a registered model).
        #[arg(long)]
        route_mechanical_to: Option<String>,
        #[arg(long, default_value_t = 100)]
        priority: u32,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        fallback: Vec<String>,
        #[arg(long, help = "Compatibility no-op; route creation is always disabled")]
        disabled: bool,
    },
}

#[derive(Subcommand)]
enum RecipesAction {
    /// List the curated savings recipes (name, what it optimizes, lane).
    List,
    /// Show one recipe's route-set (humanized) and its savings lane.
    Show {
        /// Recipe slug (see `tt recipes list`).
        name: String,
    },
    /// Apply a recipe — create its routes via the hosted gateway (requires a key).
    Apply {
        /// Recipe slug (see `tt recipes list`).
        name: String,
    },
}

/// Install ring as the process-default rustls `CryptoProvider`.
///
/// The dependency tree links BOTH providers (ring via reqwest 0.12 and
/// friends; aws-lc-rs via redis 1.x and opentelemetry-otlp 0.32's reqwest
/// 0.13), and rustls 0.23 PANICS at the first default-provider use when more
/// than one is linked and none was installed. That panic took the prod
/// gateway down at boot (OTLP exporter init) on the first deploy after the
/// #158 dependency bumps — staging missed it because only prod sets the OTLP
/// env. Must run before ANY TLS-touching init (sentry, tracing/OTLP, sqlx,
/// provider clients). Idempotent: a second call returns Err (a default
/// already exists), which is fine.
// `rustls` 0.23.49 deprecated `ring::default_provider()` in favor of `aws-lc-rs`,
// but this workspace explicitly enables `rustls` with `default-features = false,
// features = ["ring", ...]`. Keep installing `ring` explicitly until the workspace
// migrates its reqwest/sqlx TLS stack to `aws-lc-rs`.
#[allow(deprecated)]
fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

#[cfg(test)]
mod crypto_provider_tests {
    /// Regression guard for the 2026-06-12 prod boot panic: with ring and
    /// aws-lc-rs both linked, rustls has NO process default until one is
    /// installed. This asserts our install runs, wins, and is idempotent.
    #[test]
    fn install_is_idempotent_and_sets_a_default() {
        super::install_crypto_provider();
        super::install_crypto_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    install_crypto_provider();
    let config = tt_config::Config::from_env().map_err(|e| anyhow::anyhow!("config: {e}"))?;

    // Init Sentry before tracing. Guard is bound to the function's lifetime;
    // dropping it on shutdown flushes pending events.
    let _sentry_guard = config.sentry_dsn.as_deref().map(|dsn| {
        sentry::init((
            dsn,
            sentry::ClientOptions {
                release: sentry::release_name!(),
                send_default_pii: false,
                before_send: Some(std::sync::Arc::new(scrub_sensitive_event)),
                ..Default::default()
            },
        ))
    });

    // The telemetry tracing layer emits a JSON line (e.g. "tracing initialized")
    // to STDOUT on startup. That's fine for human commands, but it corrupts a
    // machine-readable `tt inspect --format json|sarif` report when that report
    // is printed to stdout (the GitHub Action does `... > results.sarif`, which
    // would otherwise prepend a log line and break SARIF parsing). The hidden
    // `tt completions <shell>` and `tt man` generators write a shell script /
    // roff man page to stdout and would be broken the same way (e.g.
    // `tt completions zsh > _tt`). When this invocation is any of those,
    // silence the stdout log layer before init by forcing the env filter off —
    // unless the operator has set RUST_LOG, in which case we honor their choice.
    if (inspect_emits_machine_output_to_stdout(std::env::args())
        || is_stdout_generator_subcommand(std::env::args())
        || audit_verify_emits_merkle_to_stdout(std::env::args())
        || proxy_report_emits_to_stdout(std::env::args())
        || mcp_runs_over_stdio(std::env::args()))
        && std::env::var_os("RUST_LOG").is_none()
    {
        // SAFETY: set before any threads are spawned that read RUST_LOG; tracing
        // init below reads it synchronously on this thread.
        std::env::set_var("RUST_LOG", "off");
    }

    // Initialize tracing via the telemetry crate so the OTLP span exporter
    // activates when `OTEL_EXPORTER_OTLP_ENDPOINT` is set (no-op JSON-stdout
    // otherwise). The guard is bound to `main`'s lifetime; dropping it on
    // shutdown flushes any buffered spans.
    let _tracing_guard = tt_telemetry::tracing::init("tokentrimmer")
        .map_err(|e| anyhow::anyhow!("tracing init: {e}"))?;

    let raw_args: Vec<String> = std::env::args().collect();
    if let Some(init_argv) = inspect_init_argv_if_requested(&raw_args) {
        let init_args = InspectInitArgs::parse_from(init_argv);
        tt_cli::ui::init(init_args.no_color);
        let opts = tt_inspect_cli::init::InitOptions::from(&init_args);
        let outcome = tt_inspect_cli::init::scaffold(&opts)?;
        print!(
            "{}",
            tt_inspect_cli::init::format_init_summary(&outcome, &opts)
        );
        return Ok(());
    }

    let cli = Cli::parse();
    tt_cli::ui::init(cli.no_color);
    match cli.command {
        Command::Gateway { migrate_only } => {
            if migrate_only {
                let url = config
                    .database_url
                    .as_deref()
                    .context("--migrate-only requires DATABASE_URL")?;
                tt_core::db::migrate_only(url).await?;
                tt_cli::ui::success("migrations applied");
                return Ok(());
            }
            run_gateway(config).await?;
        }
        Command::Inspect {
            path,
            fail_on,
            output,
            format,
            config,
            no_config,
            cost_diff,
            base,
            fail_on_cost_increase,
            budget_file,
            input_tokens,
            output_tokens,
            turns,
            cache_hit_rate,
            write_baseline,
            baseline,
            suggest_plan,
            from_db,
            org,
            window_days,
            fix,
            fix_dry_run,
            default_max_tokens,
            changed_only,
            changed_files_only,
            staged,
            only,
            exclude,
            experimental,
            include_tests,
            list_rules,
            autofix_only,
            category,
            explain,
        } => {
            if list_rules {
                let list_fmt = tt_inspect_cli::explain::ListRulesFormat::resolve(
                    format.as_deref(),
                    output.as_deref(),
                )?;
                let rules =
                    tt_inspect_cli::explain::filter_catalog(category.as_deref(), autofix_only)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                let rendered = tt_inspect_cli::explain::format_rule_list(&rules, list_fmt);
                match output.as_deref() {
                    Some(p) if !p.is_empty() && p != "-" => {
                        std::fs::write(p, &rendered).map_err(|e| {
                            anyhow::anyhow!("failed to write rule list to {p}: {e}")
                        })?;
                    }
                    _ => print!("{rendered}"),
                }
            } else if let Some(rule_id) = explain {
                let card = tt_inspect_cli::explain::format_rule_explanation(&rule_id)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                match output.as_deref() {
                    Some(p) if !p.is_empty() && p != "-" => {
                        std::fs::write(p, &card).map_err(|e| {
                            anyhow::anyhow!("failed to write explanation to {p}: {e}")
                        })?;
                    }
                    _ => print!("{card}"),
                }
            } else if path == "lsp"
                && !cost_diff
                && !suggest_plan
                && !fix
                && !fix_dry_run
                && write_baseline.is_none()
                && baseline.is_none()
                && changed_only.is_none()
                && changed_files_only.is_none()
                && !staged
                && only.is_empty()
                && exclude.is_empty()
                && config.is_none()
                && !no_config
            {
                tt_inspect_cli::lsp::run_stdio()?;
            } else if cost_diff {
                let overrides = tt_inspect_cli::cost_diff::CostProfileOverrides {
                    input_tokens,
                    output_tokens,
                    turns,
                    cache_hit_rate,
                };
                run_cost_diff(
                    &path,
                    &base,
                    output.as_deref(),
                    format.as_deref(),
                    fail_on_cost_increase,
                    budget_file.as_deref(),
                    overrides,
                )?;
            } else if suggest_plan {
                run_suggest_plan(
                    &path,
                    output.as_deref(),
                    from_db,
                    org.as_deref(),
                    window_days,
                )
                .await?;
            } else {
                let diff_target = if staged {
                    Some(tt_inspect_cli::git_diff::DiffTarget::Staged)
                } else if let Some(base_ref) = changed_only {
                    Some(tt_inspect_cli::git_diff::DiffTarget::ChangedLines { base_ref })
                } else {
                    changed_files_only.map(|base_ref| {
                        tt_inspect_cli::git_diff::DiffTarget::ChangedFilesOnly { base_ref }
                    })
                };
                run_inspect(
                    tt_inspect_cli::config::ScanScope {
                        experimental,
                        include_tests,
                    },
                    &path,
                    fail_on.as_deref(),
                    output.as_deref(),
                    format.as_deref(),
                    fix,
                    fix_dry_run,
                    default_max_tokens,
                    diff_target.as_ref(),
                    write_baseline.as_deref(),
                    baseline.as_deref(),
                    &only,
                    &exclude,
                    config.as_deref(),
                    no_config,
                )?;
            }
        }
        Command::Plan {
            input,
            output,
            example,
            apply,
            yes,
            emit_bundle,
            attestation,
        } => {
            run_plan(
                input.as_deref(),
                output.as_deref(),
                example,
                apply,
                yes,
                emit_bundle.as_deref(),
                attestation.as_deref(),
            )
            .await?;
        }
        Command::VerifyBundle { path } => {
            tt_cli::bundle::run_verify_bundle(&path)?;
        }
        Command::VerifyReceipt { receipt, key_hex } => {
            tt_cli::vcr::run_verify_receipt(&receipt, &key_hex)?;
        }
        Command::Audit {
            action:
                AuditAction::Verify {
                    path,
                    org,
                    key,
                    key_hex,
                    expected_tip,
                    merkle,
                    merkle_index,
                },
        } => {
            audit::run_audit_verify(
                path.as_deref(),
                org.as_deref(),
                key.as_deref(),
                key_hex.as_deref(),
                expected_tip.as_deref(),
                merkle,
                merkle_index,
            )?;
        }
        Command::Audit {
            action:
                AuditAction::CreateCheckpoint {
                    chain,
                    org,
                    key,
                    key_hex,
                    customer_key,
                    output,
                },
        } => {
            audit::run_audit_create_checkpoint(
                chain.as_deref(),
                &org,
                key.as_deref(),
                key_hex.as_deref(),
                &customer_key,
                output.as_deref(),
            )?;
        }
        Command::Audit {
            action:
                AuditAction::VerifyCheckpoint {
                    checkpoint,
                    chain,
                    customer_key,
                    customer_key_hex,
                    org,
                },
        } => {
            audit::run_audit_verify_checkpoint(
                &checkpoint,
                chain.as_deref(),
                customer_key.as_deref(),
                customer_key_hex.as_deref(),
                org.as_deref(),
            )?;
        }
        Command::Export {
            action: tt_cli::compress_corpus::ExportAction::CompressCorpus { input, output },
        } => {
            let count = tt_cli::compress_corpus::run_export(
                std::path::Path::new(&input),
                std::path::Path::new(&output),
            )?;
            tt_cli::ui::note(&format!(
                "exported {count} content-compression pair{} to {output}",
                if count == 1 { "" } else { "s" }
            ));
        }
        Command::Eval {
            action:
                EvalAction::Shadow {
                    shadow,
                    verdicts,
                    output,
                },
        } => {
            tt_cli::eval_shadow::run_eval_shadow(
                std::path::Path::new(&shadow),
                std::path::Path::new(&verdicts),
                std::path::Path::new(&output),
            )?;
        }
        Command::Mcp {
            transport,
            tt_api_key,
            tt_api_base,
            sse_port,
            allow_write,
            query_config,
            local_only,
            action:
                Some(McpAction::Install {
                    client,
                    dry_run,
                    reveal,
                    config_path,
                    tt_api_key: install_key,
                    tt_api_base: install_base,
                }),
        } => {
            // `tt mcp install` — the server-serve flags above are unused here
            // (the parser accepts them but this action ignores them).
            let _ = (
                transport,
                tt_api_key,
                tt_api_base,
                sse_port,
                allow_write,
                query_config,
                local_only,
            );
            tt_cli::mcp_install::run_install(
                &client.expand(),
                dry_run,
                reveal,
                config_path,
                install_key,
                install_base,
            )?;
        }
        Command::Mcp {
            transport,
            tt_api_key,
            tt_api_base,
            sse_port,
            allow_write,
            query_config,
            local_only,
            action: None,
        } => {
            use tt_mcp::{
                auth,
                cost::{CostControlBackend, HttpCostBackend},
                resources::{cost_ledger, inspect_baseline},
                tools::{
                    analyze_agent_loop_cost, budget_cache_health, compare_model_pricing,
                    cost_control, explain_rule, find_route_for, fix_prompt_cache_payload,
                    generate_inspect_config, inspect_diff, inspect_prompt_cache,
                    lookup_semantic_cache, preview_cost,
                },
                Server,
            };
            let ctx = tt_cli::context::ResolvedContext::load(tt_api_key, tt_api_base)?;
            let api_key: Option<String> = if local_only {
                None
            } else if let Some(raw_key) = ctx.api_key_string() {
                Some(auth::validate_api_key(Some(raw_key))?)
            } else {
                None
            };
            let tt_api_base = ctx.base_url;
            let session_log_dir = dirs::home_dir()
                .map(|h| h.join(".tokentrimmer").join("sessions"))
                .unwrap_or_else(|| std::path::PathBuf::from("./sessions"));
            let mut server = Server::new().with_write_enabled(allow_write);
            server
                .tools
                .register(Box::new(preview_cost::PreviewCostTool));
            server
                .tools
                .register(Box::new(find_route_for::FindRouteForTool));
            server
                .tools
                .register(Box::new(compare_model_pricing::CompareModelPricingTool));
            server
                .tools
                .register(Box::new(explain_rule::ExplainRuleTool));
            server
                .tools
                .register(Box::new(generate_inspect_config::GenerateInspectConfigTool));
            server
                .tools
                .register(Box::new(analyze_agent_loop_cost::AnalyzeAgentLoopCostTool));
            server
                .tools
                .register(Box::new(inspect_diff::InspectDiffTool));
            server
                .tools
                .register(Box::new(inspect_prompt_cache::InspectPromptCacheTool));
            server.tools.register(Box::new(
                fix_prompt_cache_payload::FixPromptCachePayloadTool,
            ));
            match api_key.as_deref() {
                Some(k) => {
                    server.tools.register(Box::new(
                        budget_cache_health::GetBudgetAndCacheHealthTool::with_http_gateway(
                            session_log_dir,
                            tt_api_base.clone(),
                            k.to_string(),
                            reqwest::Client::new(),
                        ),
                    ));
                }
                None => {
                    server.tools.register(Box::new(
                        budget_cache_health::GetBudgetAndCacheHealthTool::local_only(
                            session_log_dir,
                        ),
                    ));
                }
            }
            server.tools.register(Box::new(
                tt_mcp::tools::get_repo_context::GetRepoContextTool,
            ));
            let remote_key = api_key.clone().unwrap_or_default();
            server
                .tools
                .register(Box::new(lookup_semantic_cache::LookupSemanticCacheTool {
                    base_url: tt_api_base.clone(),
                    api_key: remote_key.clone(),
                    http: reqwest::Client::new(),
                }));
            server
                .tools
                .register(Box::new(tt_mcp::tools::simulate_plan::SimulatePlanTool {
                    base_url: tt_api_base.clone(),
                    api_key: remote_key.clone(),
                    http: reqwest::Client::new(),
                }));
            server
                .resources
                .register(Box::new(cost_ledger::CostLedgerResource));
            server
                .resources
                .register(Box::new(inspect_baseline::InspectBaselineResource));
            server.resources.register(Box::new(
                tt_mcp::resources::plan_history::PlanHistoryResource {
                    base_url: tt_api_base.clone(),
                    api_key: remote_key,
                    http: reqwest::Client::new(),
                },
            ));

            // Real, store-backed key verification (design §8): when an API key
            // and a database are configured, wire a Postgres key store and have
            // the server verify the operator's own key against it on the first
            // tool/resource call, caching the bound org for the process lifetime
            // so tools act on the right tenant. Invalid/absent/revoked → the
            // call fails closed with `unauthorized` (-32001) via `tt_auth::verify`
            // (no reimplemented crypto, no timing oracle). Without a DB there is
            // no key store to verify against, so we fall back to the transport's
            // loopback bearer guard alone — mirroring the gateway's documented
            // dev-mode posture. In zero-key local mode (`--local-only` or no
            // TT_API_KEY), all local offline tools run without a DB or key.
            if let Some(ref key) = api_key {
                if let Some(db_url) = config.database_url.as_deref() {
                    match tt_core::connect(db_url, 5).await {
                        Ok(pool) => {
                            let store: std::sync::Arc<dyn tt_auth::KeyStore> =
                                std::sync::Arc::new(tt_auth::postgres::PostgresKeyStore::new(pool));
                            let authenticator = auth::Authenticator::new(store, key.clone());

                            match authenticator.context().await {
                                Ok(ctx) => {
                                    let org_id = ctx.org_id;
                                    let backend: std::sync::Arc<dyn CostControlBackend> =
                                        std::sync::Arc::new(HttpCostBackend {
                                            gateway_base: tt_api_base.clone(),
                                            api_key: key.clone(),
                                            http: reqwest::Client::new(),
                                        });
                                    server.tools.register(Box::new(
                                        cost_control::GetSpendTodayTool {
                                            backend: backend.clone(),
                                            org_id,
                                        },
                                    ));
                                    server.tools.register(Box::new(
                                        cost_control::CheckBudgetRemainingTool {
                                            backend: backend.clone(),
                                            org_id,
                                        },
                                    ));
                                    server.tools.register(Box::new(
                                        cost_control::SetCostLimitTool { backend, org_id },
                                    ));
                                    tracing::info!(
                                        "MCP cost-control tools registered (org-scoped); read backend: gateway GET /v1/spend"
                                    );
                                    if allow_write {
                                        server.register_write_tools(
                                            org_id,
                                            tt_api_base.clone(),
                                            tt_api_base.clone(),
                                            key.clone(),
                                            reqwest::Client::new(),
                                        );
                                        tracing::info!(
                                            "MCP write tools registered (add_route, apply_plan; org-scoped)"
                                        );
                                    }
                                }
                                Err(e) => {
                                    if allow_write {
                                        anyhow::bail!(
                                            "--allow-write requires a verified operator key, but verification failed: {e}"
                                        );
                                    }
                                    tracing::error!(error = %e, "MCP operator key verification failed; cost-control tools not registered");
                                }
                            }

                            server = server.with_authenticator(authenticator);
                            tracing::info!(
                                "MCP key store: Postgres-backed (operator key verified on first call)"
                            );
                        }
                        Err(e) => {
                            if allow_write {
                                anyhow::bail!(
                                    "--allow-write requires store-backed key verification, but the database connection failed: {e}"
                                );
                            }
                            tracing::error!(error = %e, "MCP db connect failed; serving with loopback bearer guard only (no store-backed verification)");
                        }
                    }
                } else {
                    if allow_write {
                        anyhow::bail!(
                            "--allow-write requires DATABASE_URL: write tools are org-scoped and need store-backed key verification; refusing to start a writable MCP server without it"
                        );
                    }
                    tracing::warn!("DATABASE_URL not set; MCP serving with loopback bearer guard only (no store-backed key verification); cost-control tools require a verified org and are not registered");
                }
            } else {
                if allow_write {
                    anyhow::bail!(
                        "--allow-write requires DATABASE_URL and TT_API_KEY (cannot run in zero-key / --local-only mode)"
                    );
                }
                tracing::info!(
                    "MCP starting in zero-key local offline mode (local tools enabled; set TT_API_KEY for hosted gateway tools)"
                );
            }

            // Query-offload tools (`run_query`, `list_datasets`): the
            // operator config file is the explicit opt-in — no config means
            // the tools are never registered (`tools/list` omits them,
            // `tools/call` returns MethodNotFound). A supplied-but-invalid
            // config FAILS BOOT (fail closed, the --allow-write posture);
            // building the registry connects any postgres pools, so a bad
            // DSN also refuses to start. Query tools are local-data only and
            // need no DATABASE_URL/org binding.
            if let Some(cfg_path) = query_config {
                let qcfg = tt_mcp::query::QueryConfig::load(&cfg_path).map_err(|e| {
                    anyhow::anyhow!(
                        "--query-config {}: refusing to start: {e}",
                        cfg_path.display()
                    )
                })?;
                let registry = qcfg.build_registry().await.map_err(|e| {
                    anyhow::anyhow!(
                        "--query-config {}: refusing to start: {e}",
                        cfg_path.display()
                    )
                })?;
                let ledger_path = tt_mcp::query::ledger::ExecutionLedger::default_path();
                server.register_query_tools(
                    Arc::new(registry),
                    Arc::new(tt_mcp::query::cache::QueryCache::default()),
                    Arc::new(tt_mcp::query::ledger::ExecutionLedger::new(ledger_path)),
                    qcfg.limits(),
                );
                tracing::info!(
                    "MCP query tools registered (run_query, list_datasets; gated by the operator query config)"
                );
            }

            match transport.as_str() {
                "stdio" => {
                    server.run_stdio().await?;
                }
                "http" => {
                    let token = api_key.ok_or_else(|| {
                        anyhow::anyhow!(
                            "--transport http requires TT_API_KEY for loopback bearer auth (run `tt login`, pass --tt-api-key, or use default `--transport stdio` for zero-key local mode)"
                        )
                    })?;
                    let addr: std::net::SocketAddr = format!("127.0.0.1:{sse_port}")
                        .parse()
                        .context("invalid HTTP bind address")?;
                    server.run_http(addr, token).await?;
                }
                "sse" => {
                    // Deprecated HTTP+SSE transport (MCP 2024-11-05); prefer `http`.
                    let token = api_key.ok_or_else(|| {
                        anyhow::anyhow!(
                            "--transport sse requires TT_API_KEY for loopback bearer auth (run `tt login`, pass --tt-api-key, or use default `--transport stdio` for zero-key local mode)"
                        )
                    })?;
                    let addr: std::net::SocketAddr = format!("127.0.0.1:{sse_port}")
                        .parse()
                        .context("invalid SSE bind address")?;
                    server.run_sse(addr, token).await?;
                }
                other => {
                    anyhow::bail!(
                        "unsupported MCP transport `{other}` (supported: stdio, http, sse[deprecated])"
                    )
                }
            }
        }
        Command::Login {
            token,
            base_url,
            no_browser,
        } => {
            tt_cli::account::login(token, base_url, no_browser).await?;
        }
        Command::Logout => {
            tt_cli::account::logout()?;
        }
        Command::Whoami { check } => {
            tt_cli::account::whoami(check).await?;
        }
        Command::Doctor => {
            tt_cli::doctor::run().await?;
        }
        Command::Connect { lang, reveal } => {
            if let Err(e) = tt_cli::account::connect(lang, reveal) {
                tt_cli::ui::error(&format!("{e:#}"));
                std::process::exit(1);
            }
        }
        Command::Chat {
            model,
            system,
            resume,
            tools,
            max_context,
            no_tool_trim,
            compact,
            compact_every,
            compact_model,
            server_loop,
            tt_api_key,
            tt_api_base,
        } => {
            tt_cli::chat::run(tt_cli::chat::RunOpts {
                model,
                system,
                resume,
                tools,
                max_context,
                no_tool_trim,
                compact,
                compact_every,
                compact_model,
                server_loop,
                flag_key: tt_api_key,
                flag_base: tt_api_base,
            })
            .await?;
        }
        Command::Models {
            tt_api_key,
            tt_api_base,
        } => {
            tt_cli::catalog::run(tt_api_key, tt_api_base).await?;
        }
        Command::Capabilities {
            json,
            tt_api_key,
            tt_api_base,
        } => {
            tt_cli::capabilities::run(tt_api_key, tt_api_base, json).await?;
        }
        Command::Advise {
            path,
            describe,
            model,
            server_loop,
            tt_api_key,
            tt_api_base,
        } => {
            tt_cli::advise::run(path, describe, model, server_loop, tt_api_key, tt_api_base)
                .await?;
        }
        Command::CiComment {
            path,
            base,
            monthly_calls,
            max_increase,
        } => {
            tt_cli::ci_comment::run_ci_comment(tt_cli::ci_comment::CiCommentOpts {
                path,
                base,
                monthly_calls,
                max_allowed_monthly_increase_usd: max_increase,
            })?;
        }
        Command::Docprep { path, json } => {
            tt_cli::docprep::run(&path, json)?;
        }
        Command::Embed {
            input,
            model,
            dimensions,
            encoding_format,
            cost_limit,
            json,
            tt_api_key,
            tt_api_base,
        } => {
            tt_cli::embed::run(
                input,
                model,
                dimensions,
                encoding_format,
                cost_limit,
                json,
                tt_api_key,
                tt_api_base,
            )
            .await?;
        }
        Command::Init {
            path,
            language,
            framework,
            interactive,
            upgrade,
            force,
            diff,
            skip_baseline,
            skip_hooks,
            skip_workflows,
            dry_run,
            ai,
            model,
            tt_api_key,
            tt_api_base,
        } => {
            use tt_cli::init::{run, RunOptions};
            let root = path
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap());
            let opts = RunOptions {
                root: root.clone(),
                language_override: language,
                framework_override: framework,
                interactive,
                upgrade,
                force,
                diff_only: diff,
                skip_baseline,
                skip_hooks,
                skip_workflows,
                dry_run,
                tt_cli_version: env!("CARGO_PKG_VERSION").to_string(),
            };
            // `init::run` already prints a styled summary (V1b); no second one.
            run(opts).context("tt init failed")?;
            // Opt-in AI pass: tailors the just-written artifacts. Skipped on a dry run.
            if ai && !dry_run {
                tt_cli::init::ai_tailor(&root, model, tt_api_key, tt_api_base)
                    .await
                    .context("tt init --ai pass failed")?;
            }
        }
        Command::Retrieval { action } => {
            use tt_cli::retrieval as cli_retrieval;
            match action {
                RetrievalAction::DocAdd {
                    corpus,
                    path,
                    openai_key,
                    dsn,
                } => {
                    cli_retrieval::add_doc(&corpus, std::path::Path::new(&path), &openai_key, dsn)
                        .await?;
                }
                RetrievalAction::Search {
                    corpus,
                    query,
                    k,
                    openai_key,
                    dsn,
                } => {
                    cli_retrieval::search(&corpus, &query, k, &openai_key, dsn).await?;
                }
            }
        }
        Command::Route {
            action,
            tt_api_key,
            tt_api_base,
        } => {
            use tt_cli::route::{AddArgs, CatalogCmd, RouteCmd};
            let cmd = match action {
                RouteAction::List => RouteCmd::List,
                RouteAction::Show { id } => RouteCmd::Show(id),
                RouteAction::Rm { id } => RouteCmd::Rm(id),
                RouteAction::Catalog { action } => RouteCmd::Catalog(match action {
                    CatalogAction::Enable => CatalogCmd::Enable,
                    CatalogAction::Disable => CatalogCmd::Disable,
                    CatalogAction::Status => CatalogCmd::Status,
                }),
                RouteAction::Add {
                    always,
                    from,
                    to,
                    when_has_images,
                    when_has_audio,
                    when_has_documents,
                    when_tag,
                    when_prompt_contains,
                    when_cost_gt,
                    when_cost_lt,
                    when_p95_gt,
                    max_cost,
                    disable_cache,
                    batch,
                    agentic_budget,
                    keep_recent,
                    elide_stale_tools,
                    route_mechanical_to,
                    priority,
                    name,
                    fallback,
                    disabled,
                } => RouteCmd::Add(Box::new(AddArgs {
                    always,
                    from,
                    to,
                    when_has_images,
                    when_has_audio,
                    when_has_documents,
                    when_tag,
                    when_prompt_contains,
                    when_cost_gt,
                    when_cost_lt,
                    when_p95_gt,
                    max_cost,
                    disable_cache,
                    batch,
                    agentic_budget,
                    keep_recent,
                    elide_stale_tools,
                    route_mechanical_to,
                    priority,
                    name,
                    fallback,
                    disabled,
                })),
            };
            if let Err(e) = tt_cli::route::run(cmd, tt_api_key, tt_api_base).await {
                tt_cli::ui::error(&format!("{e:#}"));
                std::process::exit(1);
            }
        }
        Command::Recipes {
            action,
            tt_api_key,
            tt_api_base,
        } => {
            use tt_cli::recipes::RecipesCmd;
            let cmd = match action {
                RecipesAction::List => RecipesCmd::List,
                RecipesAction::Show { name } => RecipesCmd::Show(name),
                RecipesAction::Apply { name } => RecipesCmd::Apply(name),
            };
            if let Err(e) = tt_cli::recipes::run(cmd, tt_api_key, tt_api_base).await {
                tt_cli::ui::error(&format!("{e:#}"));
                std::process::exit(1);
            }
        }
        Command::Proxy {
            action:
                Some(ProxyAction::Report {
                    days,
                    today,
                    format,
                    output,
                    session_log,
                }),
            ..
        } => {
            tt_cli::proxy::report::run_to_output(days, today, format, session_log, output)?;
        }
        Command::Proxy {
            action: Some(ProxyAction::Status { port, host, format }),
            ..
        } => {
            tt_cli::proxy::status::run_status(&host, port, format).await?;
        }
        Command::Proxy {
            action:
                Some(ProxyAction::Env {
                    shell,
                    port,
                    host,
                    unset,
                }),
            ..
        } => {
            tt_cli::proxy::env::run_env(shell, &host, port, unset)?;
        }
        Command::Proxy {
            action:
                Some(ProxyAction::Run {
                    budget,
                    enforce_budget,
                    mode,
                    show_prefix_diff,
                    canonicalize_tools,
                    port,
                    bind,
                    tt_api_key,
                    tt_api_base,
                    upstream_gemini,
                    session_log,
                    trace_out,
                    summary_json,
                    no_preview,
                    command,
                }),
            ..
        } => {
            use tt_cli::proxy::{
                config::{validate_session_budget_usd, Config},
                run::{resolve_run_mode, run_with_config_and_summary},
            };
            if let Some(budget_usd) = budget {
                if let Err(err) = validate_session_budget_usd(budget_usd) {
                    anyhow::bail!("{err}");
                }
            }
            let bind_addr: std::net::IpAddr = bind.parse().context("invalid --bind address")?;
            let ctx = tt_cli::context::ResolvedContext::load(tt_api_key, tt_api_base)?;
            let api_key = ctx.api_key_string();
            let resolved_mode = resolve_run_mode(mode, api_key.is_some());
            let no_color = cli.no_color || std::env::var_os("NO_COLOR").is_some();
            let mut cfg = Config::build(
                port,
                bind_addr,
                resolved_mode,
                api_key,
                true,
                no_preview,
                session_log.map(std::path::PathBuf::from),
            )
            .with_session_budget_usd(budget)
            .with_enforce_session_budget(enforce_budget)
            .with_no_color(no_color)
            .with_show_prefix_diff(show_prefix_diff)
            .with_canonicalize_tools(canonicalize_tools)
            .with_trace_out(trace_out);
            if let Some(gemini_url) = upstream_gemini {
                cfg = cfg.with_upstream_gemini(gemini_url);
            }
            cfg.gateway_base_url = ctx.base_url;
            let outcome =
                run_with_config_and_summary(cfg, &command, true, summary_json.as_deref()).await?;
            if outcome.exit_code != 0 {
                std::process::exit(outcome.exit_code);
            }
        }
        Command::Proxy {
            action:
                Some(ProxyAction::Analyze {
                    trace_path,
                    format,
                    max_cost_usd,
                    fail_on_thrash,
                }),
            ..
        } => {
            tt_cli::proxy::analyze::run_analyze(&trace_path, format, max_cost_usd, fail_on_thrash)?;
        }
        Command::Proxy {
            port,
            bind,
            mode,
            tt_api_key,
            tt_api_base,
            upstream_gemini,
            no_tui,
            no_preview,
            session_log,
            session_budget_usd,
            enforce_session_budget,
            show_prefix_diff,
            canonicalize_tools,
            trace_out,
            action: None,
        } => {
            use tt_cli::proxy::{
                config::{validate_session_budget_usd, Config, CredentialPolicy},
                listener::run as run_listener,
            };
            if let Some(budget) = session_budget_usd {
                if let Err(err) = validate_session_budget_usd(budget) {
                    anyhow::bail!("{err}");
                }
            }
            let bind_addr: std::net::IpAddr = bind.parse().context("invalid --bind address")?;
            let ctx = tt_cli::context::ResolvedContext::load(tt_api_key, tt_api_base)?;
            let api_key = ctx.api_key_string();
            if mode.contract().credential_policy == CredentialPolicy::TokenTrimmer
                && api_key.is_none()
            {
                anyhow::bail!(
                    "--mode gateway requires a key — run `tt login --token <KEY>`, \
                     pass --tt-api-key, or set TT_API_KEY"
                );
            }
            let no_color = cli.no_color || std::env::var_os("NO_COLOR").is_some();
            let mut cfg = Config::build(
                port,
                bind_addr,
                mode,
                api_key,
                no_tui,
                no_preview,
                session_log.map(std::path::PathBuf::from),
            )
            .with_session_budget_usd(session_budget_usd)
            .with_enforce_session_budget(enforce_session_budget)
            .with_no_color(no_color)
            .with_show_prefix_diff(show_prefix_diff)
            .with_canonicalize_tools(canonicalize_tools)
            .with_trace_out(trace_out);
            if let Some(gemini_url) = upstream_gemini {
                cfg = cfg.with_upstream_gemini(gemini_url);
            }
            cfg.gateway_base_url = ctx.base_url;
            cfg.validate_session_budget().map_err(anyhow::Error::msg)?;
            cfg.validate_identity_boundary()
                .map_err(anyhow::Error::msg)?;
            run_listener(cfg).await.context("tt proxy listener")?;
        }
        Command::Context {
            task,
            path,
            format,
            max_files,
            token_budget,
        } => {
            repo_context::run(&path, &task, &format, max_files, token_budget)?;
        }
        Command::Agent {
            action,
            tt_api_key,
            tt_api_base,
        } => match action {
            AgentAction::Run {
                prompt,
                model,
                system,
                tools,
                max_turns,
                max_cost,
                tag,
            } => {
                tt_cli::agent::run(tt_cli::agent::RunOpts {
                    prompt,
                    model,
                    system,
                    tools,
                    max_turns,
                    max_cost,
                    tag,
                    flag_key: tt_api_key,
                    flag_base: tt_api_base,
                })
                .await?;
            }
            AgentAction::Runs => {
                tt_cli::agent::list_runs(tt_api_key, tt_api_base).await?;
            }
        },
        Command::Code { action } => match action {
            CodeAction::Run {
                prompt,
                runner,
                model,
                repository,
                session_id,
                plan_reference,
                marginal_cash_micros,
                allocated_plan_micros,
                bridge_path,
                vendor_executable,
                receipt,
            } => {
                use tt_cli::agent_policy::{
                    load_repository_policy, resolve_agent_policy, OrganizationPolicyMode,
                    PolicyCostBasis,
                };

                let repository = std::fs::canonicalize(&repository)
                    .with_context(|| format!("open repository {}", repository.display()))?;
                let repository_policy = load_repository_policy(&repository)?;
                let selected_runner: tt_cli::agent_policy::AgentRunner = runner.into();
                let provider = match runner {
                    CodeRunnerArg::CodexSdk | CodeRunnerArg::CodexCli => "openai",
                    CodeRunnerArg::ClaudeAgentSdk | CodeRunnerArg::ClaudeCli => "anthropic",
                };
                let mut task_policy = repository_policy.policy.clone();
                task_policy
                    .inference
                    .allowed_runners
                    .retain(|candidate| *candidate == selected_runner);
                task_policy
                    .inference
                    .allowed_providers
                    .retain(|candidate| candidate == provider);
                task_policy
                    .inference
                    .allowed_models
                    .retain(|candidate| candidate == &model);
                task_policy
                    .inference
                    .allowed_cost_bases
                    .retain(|basis| *basis == PolicyCostBasis::Subscription);
                task_policy.budgets.max_subscription_marginal_cash_micros = marginal_cash_micros;
                task_policy.budgets.max_subscription_allocated_micros =
                    allocated_plan_micros.unwrap_or(0);
                let policy = resolve_agent_policy(
                    OrganizationPolicyMode::NotConfigured,
                    &repository_policy,
                    Some(&task_policy),
                    None,
                )?;
                let vendor_executable = vendor_executable
                    .map(|path| {
                        std::fs::canonicalize(&path)
                            .with_context(|| format!("open vendor executable {}", path.display()))
                    })
                    .transpose()?;
                let plan_reference = plan_reference.unwrap_or_else(|| match runner {
                    CodeRunnerArg::CodexSdk | CodeRunnerArg::CodexCli => {
                        "local-codex-session".into()
                    }
                    CodeRunnerArg::ClaudeAgentSdk | CodeRunnerArg::ClaudeCli => {
                        "local-claude-session".into()
                    }
                });
                let report = tt_cli::local_agent::run_local_agent(
                    tt_cli::local_agent::LocalAgentRequest {
                        repository,
                        prompt,
                        runner: selected_runner,
                        model,
                        session_id,
                        plan_reference,
                        marginal_cash_micros,
                        allocated_plan_micros,
                        bridge_path,
                        vendor_executable,
                    },
                    &policy,
                )
                .await?;
                let failed = report.status == tt_cli::local_agent::LocalRunStatus::Failed;
                let encoded = serde_json::to_string_pretty(&report)?;
                if let Some(path) = receipt {
                    std::fs::write(&path, encoded.as_bytes())
                        .with_context(|| format!("write run evidence {}", path.display()))?;
                }
                println!("{encoded}");
                if failed {
                    anyhow::bail!("local coding-agent run failed; complete evidence emitted");
                }
            }
        },
        Command::Harness {
            prompt,
            repository,
            model,
            context_tokens,
            max_turns,
            max_cost,
            tag,
            fusion,
            strategy,
            members,
            arbiter,
            quorum,
            tt_api_key,
            tt_api_base,
        } => {
            tt_cli::harness::run_harness(tt_cli::harness::HarnessOpts {
                prompt,
                repository,
                model,
                context_tokens: context_tokens.unwrap_or(tt_cli::harness::DEFAULT_CONTEXT_TOKENS),
                max_turns,
                max_cost,
                tag,
                flag_key: tt_api_key,
                flag_base: tt_api_base,
                fusion,
                strategy,
                members,
                arbiter,
                quorum,
            })
            .await?;
        }
        Command::Batch {
            action,
            tt_api_key,
            tt_api_base,
        } => {
            tt_cli::batch::run(tt_cli::batch::RunOpts {
                action,
                flag_key: tt_api_key,
                flag_base: tt_api_base,
            })
            .await?;
        }
        Command::Workflow { action } => match action {
            WorkflowAction::Check {
                file,
                inputs,
                baseline,
                fail_on_cost_increase,
                output,
            } => {
                tt_cli::workflow::check(file, inputs, baseline, fail_on_cost_increase, output)?;
            }
        },
        Command::Completions { shell } => {
            let mut cmd = Cli::command();
            let bin_name = cmd.get_name().to_string();
            clap_complete::generate(shell, &mut cmd, bin_name, &mut std::io::stdout());
        }
        Command::Man => {
            clap_mangen::Man::new(Cli::command())
                .render(&mut std::io::stdout())
                .context("rendering man page")?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Sentry event scrubbing — runs before any event is sent upstream.
// ---------------------------------------------------------------------------

/// Names that may carry secrets when a panic captures locals or request data.
/// Matched case-insensitively against header names, frame variable names, and
/// extra-field keys before the event leaves the process.
const SENSITIVE_KEY_FRAGMENTS: &[&str] = &[
    "authorization",
    "api_key",
    "apikey",
    "api-key",
    "token",
    "secret",
    "password",
    "cookie",
    "tt_master_key",
    "tt_live_",
    "tt_test_",
    "sk_live_",
    "sk_test_",
    "bearer",
    "database_url",
    "redis_url",
    "sentry_dsn",
];

const SCRUB_PLACEHOLDER: &str = "[Filtered]";

fn key_is_sensitive(k: &str) -> bool {
    let lower = k.to_ascii_lowercase();
    SENSITIVE_KEY_FRAGMENTS.iter().any(|f| lower.contains(f))
}

/// Strip sensitive values from an Event before Sentry uploads it.
///
/// Conservative: we redact whole fields whose name *looks* sensitive rather
/// than trying to detect secrets in arbitrary value bodies. False positives
/// (scrubbing something that wasn't actually a secret) are vastly preferable
/// to false negatives.
fn scrub_sensitive_event(
    mut event: sentry::protocol::Event<'static>,
) -> Option<sentry::protocol::Event<'static>> {
    // Request headers / cookies / query string are the most common leak path.
    if let Some(req) = event.request.as_mut() {
        req.cookies = None;
        req.query_string = None;
        for (k, v) in req.headers.iter_mut() {
            if key_is_sensitive(k) {
                *v = SCRUB_PLACEHOLDER.to_string();
            }
        }
        for (k, v) in req.env.iter_mut() {
            if key_is_sensitive(k) {
                *v = SCRUB_PLACEHOLDER.to_string();
            }
        }
    }

    // Exception stacktraces can carry captured locals.
    for ex in event.exception.iter_mut() {
        if let Some(st) = ex.stacktrace.as_mut() {
            for frame in st.frames.iter_mut() {
                for (k, v) in frame.vars.iter_mut() {
                    if key_is_sensitive(k) {
                        *v = serde_json::Value::String(SCRUB_PLACEHOLDER.to_string());
                    }
                }
            }
        }
    }
    if let Some(st) = event.stacktrace.as_mut() {
        for frame in st.frames.iter_mut() {
            for (k, v) in frame.vars.iter_mut() {
                if key_is_sensitive(k) {
                    *v = serde_json::Value::String(SCRUB_PLACEHOLDER.to_string());
                }
            }
        }
    }

    // Extras and tags that downstream code attached.
    for (k, v) in event.extra.iter_mut() {
        if key_is_sensitive(k) {
            *v = serde_json::Value::String(SCRUB_PLACEHOLDER.to_string());
        }
    }
    for (k, v) in event.tags.iter_mut() {
        if key_is_sensitive(k) {
            *v = SCRUB_PLACEHOLDER.to_string();
        }
    }

    Some(event)
}

// ---------------------------------------------------------------------------
// `tt gateway` implementation
// ---------------------------------------------------------------------------

/// Opt-in env var that allows binding a non-loopback address WITHOUT a key
/// store. With it set to `1` the gateway serves unauthenticated traffic as a
/// BYO-key passthrough — callers supply their own upstream provider key as
/// the Bearer token; the operator's env provider keys are still never served.
const ALLOW_UNAUTHENTICATED_PUBLIC_BIND_VAR: &str = "TT_ALLOW_UNAUTHENTICATED_PUBLIC_BIND";

/// Decide which IP the gateway binds, failing closed when an unauthenticated
/// deployment would be exposed beyond loopback.
///
/// Without a persistent key store the auth middleware cannot verify anyone —
/// every caller is anonymous — so a non-loopback bind would serve the open
/// internet (or LAN) as an anonymous proxy. The matrix:
///
/// * key store configured → today's behavior: `TT_BIND_ADDR` or 0.0.0.0.
/// * no key store, no `TT_BIND_ADDR` → loopback (dev mode keeps working).
/// * no key store, loopback `TT_BIND_ADDR` → honored.
/// * no key store, non-loopback `TT_BIND_ADDR` → refused unless
///   `TT_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1`.
fn resolve_gateway_bind(
    configured: Option<std::net::IpAddr>,
    key_store_configured: bool,
    public_opt_in: bool,
) -> anyhow::Result<std::net::IpAddr> {
    use std::net::{IpAddr, Ipv4Addr};

    if key_store_configured {
        return Ok(configured.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)));
    }
    match configured {
        None => Ok(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        Some(ip) if ip.is_loopback() || public_opt_in => Ok(ip),
        Some(ip) => anyhow::bail!(
            "refusing to bind {ip}: no persistent key store is configured (DATABASE_URL \
             unset), so every caller is anonymous and a non-loopback bind would serve an \
             unauthenticated proxy. Fix one of: set DATABASE_URL to enable tt_live_* key \
             verification; bind loopback (unset TT_BIND_ADDR or set TT_BIND_ADDR=127.0.0.1); \
             or, to knowingly run an unauthenticated BYO-key passthrough, set \
             {ALLOW_UNAUTHENTICATED_PUBLIC_BIND_VAR}=1"
        ),
    }
}

/// Opt-in env var that re-enables the process-env credential fallback behind
/// the Postgres store (see [`tt_auth::ALLOW_ENV_CREDENTIAL_FALLBACK_VAR`]).
const ALLOW_ENV_CREDENTIAL_FALLBACK_VAR: &str = tt_auth::ALLOW_ENV_CREDENTIAL_FALLBACK_VAR;

/// Build the provider credential store for the gateway.
///
/// * No DB pool → there is no key store, nothing can verify callers, and the
///   operator's env provider keys (`OPENAI_API_KEY`, …) must never be served:
///   no credential store is wired at all, which makes the chat handler fall
///   back to forwarding the caller's own Bearer key upstream (dev mode,
///   loopback-guarded at boot).
/// * DB pool + valid `TT_MASTER_KEY` → the per-org Postgres store, **BYO-only
///   by default** (P0 #9): an org with no stored credential for a provider
///   gets an actionable `missing_provider_credential` error — it never
///   silently rides the operator's env keys (provider-ToS / resale and
///   surprise-spend exposure on the hosted gateway). Setting
///   `TT_ALLOW_ENV_CREDENTIAL_FALLBACK=1` chains the env store behind
///   Postgres for single-tenant self-host / dogfood deployments.
/// * DB pool + missing/bad `TT_MASTER_KEY` → fail closed (no credential
///   store; verified orgs cannot resolve upstream credentials) unless the env
///   fallback is explicitly opted in, which restores the env-only dogfood
///   mode.
fn build_credential_store(
    db_pool: Option<&sqlx::PgPool>,
    allow_env_fallback: bool,
) -> Option<Arc<dyn tt_auth::ProviderCredentialStore>> {
    let pool = match db_pool {
        Some(pool) => pool,
        None => {
            tracing::warn!(
                "no DB pool → no key store; provider credential store disabled — operator env \
                 provider keys are never served to unverified callers (requests forward the \
                 caller's own Bearer key upstream)"
            );
            return None;
        }
    };
    match tt_auth::postgres::PostgresProviderCredentialStore::from_env(pool.clone()) {
        Ok(pg) if allow_env_fallback => {
            tracing::warn!(
                "provider credentials: Postgres primary + process-env fallback \
                 ({ALLOW_ENV_CREDENTIAL_FALLBACK_VAR}=1). Single-tenant/self-host only — every \
                 org without a stored credential is served the operator's env provider keys"
            );
            Some(Arc::new(tt_auth::ChainedProviderCredentialStore::new(
                pg,
                tt_auth::EnvProviderCredentialStore::new(),
            )))
        }
        Ok(pg) => {
            tracing::info!(
                "provider credentials: Postgres only (BYO-only). Orgs without a stored \
                 credential get `missing_provider_credential`; set \
                 {ALLOW_ENV_CREDENTIAL_FALLBACK_VAR}=1 to re-enable the process-env fallback \
                 for single-tenant/dogfood deployments"
            );
            Some(Arc::new(pg))
        }
        Err(e) if allow_env_fallback => {
            tracing::warn!(
                error = %e,
                "Postgres credential store unavailable (TT_MASTER_KEY missing / bad); serving \
                 env-only provider credentials ({ALLOW_ENV_CREDENTIAL_FALLBACK_VAR}=1)"
            );
            Some(Arc::new(tt_auth::EnvProviderCredentialStore::new()))
        }
        Err(e) => {
            tracing::error!(
                error = %e,
                "Postgres credential store unavailable (TT_MASTER_KEY missing / bad) and \
                 {ALLOW_ENV_CREDENTIAL_FALLBACK_VAR} is not set — wiring NO credential store. \
                 Operator env provider keys are never served; verified orgs cannot resolve \
                 upstream credentials until TT_MASTER_KEY is fixed (or, for single-tenant \
                 deployments, the env fallback is explicitly opted in)"
            );
            None
        }
    }
}

/// Boot the Gateway HTTP server.
///
/// Reads config from env (see [`tt_config::Config::from_env`]). A configured
/// database is a hard dependency: connect, migration, and exact-ledger
/// readback must all succeed before bind. An absent database remains supported
/// only for explicit loopback development. Redis is optional only in that local
/// mode; hosted manifests require it for shared pre-auth abuse limits. Bind /
/// serve are fatal, including refusal to expose a DB-less gateway without an
/// explicit unsafe public-bind opt-in.
async fn connect_configured_gateway_database(
    url: &str,
    boot_timeout: std::time::Duration,
) -> anyhow::Result<sqlx::PgPool> {
    let pool = tokio::time::timeout(boot_timeout, tt_core::connect(url, 10))
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "configured DATABASE_URL connection timed out after {} seconds; refusing to start without persistence",
                boot_timeout.as_secs()
            )
        })?
        .context("configured DATABASE_URL connection failed; refusing to start without persistence")?;
    tt_core::migrate(&pool).await.context(
        "gateway schema migration or exact-ledger verification failed; refusing to bind HTTP",
    )?;
    Ok(pool)
}

fn redis_namespace(app_name: &str, component: &str) -> String {
    format!("tt:{app_name}:{component}")
}

/// S11: When `TT_REQUIRE_ENCRYPTED_CACHE=1` is set (the hosted role), the
/// gateway disables keyless response caches rather than falling back to plaintext.
/// With a codec, the same flag also rejects legacy plaintext reads. Unset keeps
/// explicit self-hosted plaintext/legacy compatibility; it is not a purge.
fn require_encrypted_cache() -> bool {
    std::env::var("TT_REQUIRE_ENCRYPTED_CACHE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

async fn run_gateway(config: tt_config::Config) -> anyhow::Result<()> {
    // Fail-closed bind decision, BEFORE any best-effort dependency connects:
    // a misconfigured public + unauthenticated gateway must not boot at all.
    let key_store_configured = config.database_url.is_some();
    let public_opt_in = std::env::var(ALLOW_UNAUTHENTICATED_PUBLIC_BIND_VAR).as_deref() == Ok("1");
    let bind_ip = resolve_gateway_bind(config.bind_addr, key_store_configured, public_opt_in)?;
    if !key_store_configured {
        if bind_ip.is_loopback() {
            tracing::info!(
                %bind_ip,
                "no key store configured (DATABASE_URL unset); binding loopback. Set \
                 DATABASE_URL for tt_live_* verification, or TT_BIND_ADDR + \
                 {ALLOW_UNAUTHENTICATED_PUBLIC_BIND_VAR}=1 to expose an unauthenticated \
                 BYO-key passthrough anyway"
            );
        } else {
            tracing::warn!(
                %bind_ip,
                "{ALLOW_UNAUTHENTICATED_PUBLIC_BIND_VAR}=1: serving UNAUTHENTICATED traffic \
                 on a non-loopback address. Callers must bring their own upstream provider \
                 key as the Bearer token; operator env provider keys are never served"
            );
        }
    }
    let bind = std::net::SocketAddr::new(bind_ip, config.port);

    // Every external connect is wrapped in a 5s budget so a misconfigured
    // hostname can't hang the process past Fly's health-check grace window.
    let boot_timeout = std::time::Duration::from_secs(5);

    // A configured DB is hard. Serverless Postgres (Neon scale-to-zero) can
    // exceed sqlx's default acquire timeout on first connect, so the connect
    // still has a finite boot budget; expiration is fatal rather than silently
    // dropping auth/routing/telemetry persistence.
    let db_pool: Option<sqlx::PgPool> = match config.database_url.as_deref() {
        Some(url) => {
            tracing::info!("connecting to database");
            let pool = connect_configured_gateway_database(url, boot_timeout).await?;
            tt_core::master_key_rotation::ensure_normal_boot_allowed_from_env(&pool)
                .await
                .context("master-key rotation boot fence")?;
            tracing::info!("database migrations and exact ledger verified");
            Some(pool)
        }
        None => {
            tracing::warn!("DATABASE_URL not set; gateway running without persistence");
            None
        }
    };

    // Hosted auth requires one atomic Redis counter shared across replicas and
    // restarts. Local mode may still run without Redis; its in-process limiter
    // remains deterministic and bounded per process.
    let require_shared_rate_limit =
        std::env::var("TT_REQUIRE_SHARED_RATE_LIMIT").as_deref() == Ok("true");
    let redis_app_namespace = std::env::var("FLY_APP_NAME").unwrap_or_else(|_| "local".to_string());
    let l1_namespace = redis_namespace(&redis_app_namespace, "l1");
    let rate_limit_namespace = redis_namespace(&redis_app_namespace, "rate-limit");
    let (l1_cache, shared_rate_limiter): (
        Option<Arc<dyn tt_cache::L1Cache>>,
        Option<tt_cache::RedisRateLimiter>,
    ) = match config.redis_url.as_deref() {
        Some(url) => {
            tracing::info!("connecting to redis (L1 cache + shared abuse limiter)");
            match tokio::time::timeout(
                boot_timeout,
                tt_cache::redis_impl::RedisL1Cache::connect(url, l1_namespace),
            )
            .await
            {
                Ok(Ok(c)) => {
                    let limiter = tt_cache::RedisRateLimiter::from_connection_manager(
                        c.connection_manager(),
                        rate_limit_namespace,
                    );
                    let cache = match tt_cache::ResponseCodec::from_env() {
                        Ok(Some(codec)) => {
                            tracing::info!(
                                "L1 cache enabled (response encryption on — TT_MASTER_KEY)"
                            );
                            Some(Arc::new(c.with_response_codec(codec))
                                as Arc<dyn tt_cache::L1Cache>)
                        }
                        Ok(None) => {
                            // S11: TT_REQUIRE_ENCRYPTED_CACHE=1 refuses to
                            // start the cache in plaintext. The hosted role
                            // sets this so a missing key disables this cache,
                            // not silently enables plaintext. Self-hosted deployments
                            // may leave it unset (labeled plaintext mode).
                            if crate::require_encrypted_cache() {
                                tracing::error!(
                                    "L1 cache disabled: TT_REQUIRE_ENCRYPTED_CACHE is set but TT_MASTER_KEY is not — refusing plaintext cached responses"
                                );
                                None
                            } else {
                                tracing::info!("L1 cache enabled (self-hosted plaintext — TT_MASTER_KEY unset; set TT_REQUIRE_ENCRYPTED_CACHE=1 to refuse)");
                                Some(Arc::new(c) as Arc<dyn tt_cache::L1Cache>)
                            }
                        }
                        Err(e) => {
                            tracing::error!(error = %e, "TT_MASTER_KEY invalid — L1 cache disabled (refusing to serve plaintext under a misconfigured key)");
                            None
                        }
                    };
                    (cache, Some(limiter))
                }
                Ok(Err(error)) => {
                    if require_shared_rate_limit {
                        return Err(anyhow::anyhow!(
                            "required shared rate limiter Redis connection failed: {error}"
                        ));
                    }
                    tracing::error!(%error, "redis connect failed; L1 cache disabled");
                    (None, None)
                }
                Err(_) => {
                    if require_shared_rate_limit {
                        return Err(anyhow::anyhow!(
                            "required shared rate limiter Redis connection timed out after {}s",
                            boot_timeout.as_secs()
                        ));
                    }
                    tracing::error!(
                        timeout_secs = boot_timeout.as_secs(),
                        "redis connect timed out; L1 cache disabled (check URL format — needs rediss:// native, not https:// REST)"
                    );
                    (None, None)
                }
            }
        }
        None => {
            if require_shared_rate_limit {
                return Err(anyhow::anyhow!(
                    "TT_REQUIRE_SHARED_RATE_LIMIT=true requires REDIS_URL"
                ));
            }
            tracing::warn!("REDIS_URL not set; L1 cache disabled");
            (None, None)
        }
    };

    // REL-3: create a TaskTracker so detached telemetry writes (request_logs,
    // body capture) can be drained on graceful shutdown instead of abandoned
    // on every rolling deploy / SIGTERM.
    let telemetry_tracker = tokio_util::task::TaskTracker::new();

    let mut state = tt_core::AppState::with_default_providers()
        .with_telemetry_tracker(telemetry_tracker.clone());
    if let Some(l1) = l1_cache {
        state = state.with_l1(l1, None);
    }
    if let Some(limiter) = shared_rate_limiter {
        state.argon2_cap = tt_core::middleware::argon2_cap::Argon2VerifyCap::with_shared(
            tt_core::middleware::argon2_cap::Argon2CapConfig::from_env(),
            limiter,
        );
    }
    match tt_core::GatewayPurgeAuthorizer::from_env() {
        Ok(Some(authorizer)) => {
            state = state.with_gateway_purge_authorizer(Arc::new(authorizer));
            tracing::info!(
                "signed gateway account-purge executor armed (requires Redis at request time)"
            );
        }
        Ok(None) => tracing::warn!(
            "gateway account-purge executor disabled: TT_MASTER_KEY is not configured"
        ),
        Err(error) => tracing::error!(
            error,
            "gateway account-purge executor disabled: TT_MASTER_KEY is malformed"
        ),
    }

    // REL-1: hand the Postgres pool to AppState so the `/ready` probe actually
    // checks the DB (`SELECT 1`) instead of always reporting `not_configured`.
    // Clone — the pool is reused below for the credential/key/tier/routing
    // stores. No-op when there is no DB pool (probe keeps reporting
    // `not_configured`, the honest state).
    if let Some(pool) = db_pool.as_ref() {
        state = state.with_db_pool(pool.clone());
    }
    state = gateway_budgets::configure(state, db_pool.as_ref()).await?;

    // Surface a stale embedded pricing catalog (the dormant freshness signal).
    const PRICING_STALE_DAYS: i64 = 90;
    let newest_pricing = tt_shared::pricing::catalog().catalog_max_effective_at();
    if let Some(d) = newest_pricing {
        if tt_shared::pricing::is_stale(Some(d), chrono::Utc::now(), PRICING_STALE_DAYS) {
            tracing::warn!(
                newest_effective_at = %d,
                "pricing catalog is over {PRICING_STALE_DAYS} days old — rates may be stale; refresh data/pricing.toml"
            );
        }
    }

    // Provider credentials: Postgres per-org store (when DB + `TT_MASTER_KEY`
    // are configured), BYO-only by default — an org that hasn't onboarded a
    // provider credential gets `missing_provider_credential`, never the
    // operator's env keys (P0 #9). Setting TT_ALLOW_ENV_CREDENTIAL_FALLBACK=1
    // chains the env-backed fallback (`OPENAI_API_KEY` / `ANTHROPIC_API_KEY` /
    // … in Fly secrets) behind Postgres for single-tenant dogfooding.
    //
    // SECURITY: without a DB pool there is no key store either, so callers
    // can't be verified — `build_credential_store` then wires NO store, so the
    // operator's env keys are unreachable and requests fall back to the
    // caller's own Bearer key (P0 #21 fail-closed).
    if let Some(credential_store) = build_credential_store(
        db_pool.as_ref(),
        tt_auth::env_credential_fallback_opted_in(),
    ) {
        state = state.with_credential_store(credential_store);
    }

    // Key store: Postgres when a DB pool is available. Without a key store
    // the auth middleware passes `tt_live_*` through unchallenged (dev mode);
    // with the Postgres store it does real argon2 verify against the
    // `api_keys` table populated by the cloud-repo dashboard (or the
    // forthcoming hosted issuance endpoint).
    if let Some(pool) = db_pool.as_ref() {
        state = state.with_key_store(Arc::new(tt_auth::postgres::PostgresKeyStore::new(
            pool.clone(),
        )));
        tracing::info!("key store: Postgres-backed (tt_live_* verification enabled)");
    } else {
        tracing::warn!("no DB pool; tt_live_* keys pass through without verification (dev mode)");
    }

    // Tier resolver: Postgres when available. Resolves each org's subscription
    // (tier, status) + self-serve budget cap (`org_budget_caps`) into the
    // per-request `BudgetLimits` the auth middleware enforces via
    // `dynamic_budget`. Without it the middleware enforces NO per-org tier
    // limits or budget caps (rv-tier-limits-enforcement / rv-budget-cap-ui).
    // Wrapped in a 30s-TTL cache so a webhook tier change propagates within a
    // minute without a DB hit per request. Fail-open: a resolver error falls
    // back to Free defaults, never blocking legitimate traffic.
    if let Some(pool) = db_pool.as_ref() {
        let resolver = tt_core::tier_resolver::PostgresTierResolver::new(pool.clone());
        state = state.with_tier_resolver(Arc::new(
            tt_core::tier_resolver::CachedTierResolver::new(resolver),
        ));
        tracing::info!(
            "tier resolver: Postgres-backed (per-org tier limits + budget caps enforced)"
        );
    } else {
        tracing::warn!("no DB pool; per-org tier limits + budget caps NOT enforced");
    }

    // Request + panel-leg telemetry writers: Postgres when available. The
    // dashboard reads `request_logs` for aggregate spend/savings/cache cards,
    // while `panel_legs` preserves the provider/model/cost attribution for
    // every Fusion member and arbiter. They share the same parent request ID,
    // so production must never install one writer without the other.
    if let Some(pool) = db_pool.as_ref() {
        state = state.with_request_log_writer(Arc::new(
            tt_telemetry::request_logs::postgres::PostgresRequestLogWriter::new(pool.clone()),
        ));
        state = state.with_panel_leg_writer(Arc::new(
            tt_telemetry::panel_legs::postgres::PostgresPanelLegWriter::new(pool.clone()),
        ));
        tracing::info!("request_logs + panel_legs writers: Postgres-backed");
    } else {
        tracing::warn!("no DB pool; request_logs + panel_legs writes disabled");
    }

    // Encrypted body capture: DB + TT_MASTER_KEY arms the sink, but writes
    // remain per-org opt-in via request_body_capture_settings.
    if let Some(pool) = db_pool.as_ref() {
        match tt_telemetry::body_capture::postgres::PostgresBodyCaptureWriter::from_env(
            pool.clone(),
        ) {
            Ok(Some(writer)) => {
                state = state.with_body_capture_writer(Arc::new(writer));
                tracing::info!("request body capture writer: Postgres-backed (per-org opt-in)");
            }
            Ok(None) => tracing::warn!(
                "TT_MASTER_KEY unset; encrypted request body capture writes disabled"
            ),
            Err(e) => tracing::warn!(
                error = %e,
                "TT_MASTER_KEY invalid; encrypted request body capture writes disabled"
            ),
        }
    } else {
        tracing::warn!("no DB pool; encrypted request body capture writes disabled");
    }

    // Sampled paired A/B quality judge — opt-in via TT_JUDGE_ENABLED (off by
    // default; request/response semantics change for nobody who hasn't opted
    // in). When enabled, verdicts feed the in-memory band store (live
    // /v1/preview enrichment) and — with a DB pool — land durably in the
    // `quality_verdicts` table (migration 0014, applied by the standard boot
    // migration path above) for Phase 2 attribution netting. Judge + baseline
    // costs are measurement tax recorded only there, never in request_logs.
    let judge_config = tt_core::quality_sample::JudgeConfig::from_env();
    let judge_enabled = judge_config.enabled;
    if judge_config.enabled {
        let band_store = Arc::new(tt_core::quality_sample::InMemoryJudgeBandStore::new());
        state = if let Some(pool) = db_pool.as_ref() {
            tracing::info!(
                "quality judge: paired A/B sampler enabled (verdicts → Postgres quality_verdicts)"
            );
            state.with_quality_judge_persistent(
                band_store,
                Arc::new(tt_core::quality_persist::PostgresJudgeSink::new(
                    pool.clone(),
                )),
                judge_config,
            )
        } else {
            tracing::warn!(
                "quality judge: enabled without DB pool — verdicts in-memory only (not persisted)"
            );
            state.with_quality_judge_band_store(band_store, judge_config)
        };
    }

    // L2 semantic cache — opt-in via TT_L2_SEMANTIC_CACHE=1. Needs a pgvector
    // DB pool and an OpenAI embedding key (TT_OPENAI_EMBED_KEY); the embedder
    // reuses the registered OpenAI provider. A misconfig (flag on, dependency
    // missing) degrades to a warning + L2 off rather than failing boot.
    // NOTE: L2-hit savings currently use a synthetic baseline (chat.rs); an
    // honest per-row baseline needs a `cache_entries.baseline_cost_usd` column
    // (cloud migration) — tracked separately.
    if std::env::var("TT_L2_SEMANTIC_CACHE").as_deref() == Ok("1") {
        match (
            db_pool.as_ref(),
            std::env::var("TT_OPENAI_EMBED_KEY").ok(),
            state.registry.by_id("openai"),
        ) {
            (Some(pool), Some(key), Some(openai)) => {
                let creds = tt_shared::context::ProviderCredentials {
                    api_key: tt_shared::context::SecretString::new(key),
                    base_url: None,
                    extra_headers: Vec::new(),
                };
                // COST-4(I): wrap the OpenAI embedder in the bounded in-process
                // LRU so repeated identical lookup/insert texts (re-asked
                // questions, retried requests) reuse a cached vector instead of
                // re-paying the embedding call. Pure win — `MemoizingEmbedder`
                // is transparent on a miss and exact on a hit.
                let base_embedder: Arc<dyn tt_cache::EmbeddingProvider> = Arc::new(
                    tt_cache::OpenAIEmbedder::new(openai, "text-embedding-3-small", creds),
                );
                let embedder: Arc<dyn tt_cache::EmbeddingProvider> =
                    Arc::new(tt_cache::MemoizingEmbedder::new(base_embedder));
                // SEC-2: install the per-org response codec when `TT_MASTER_KEY`
                // is set — L2 rows are then encrypted at rest. Unset → `None` →
                // today's plaintext behavior (back-compat). A *malformed*
                // master key disables L2 (warn) rather than silently serving
                // plaintext under a misconfigured key.
                let l2_with_codec = match tt_cache::ResponseCodec::from_env() {
                    Ok(Some(codec)) => {
                        tracing::info!(
                            "L2 response encryption enabled (TT_MASTER_KEY — rows encrypted at rest)"
                        );
                        Some(tt_cache::PostgresL2Cache::new(pool.clone()).with_response_codec(codec))
                    }
                    Ok(None) => {
                        // S11: same posture as L1 — refuse plaintext under
                        // TT_REQUIRE_ENCRYPTED_CACHE=1 (hosted role).
                        if crate::require_encrypted_cache() {
                            tracing::error!(
                                "L2 cache disabled: TT_REQUIRE_ENCRYPTED_CACHE is set but TT_MASTER_KEY is not — refusing plaintext cached responses"
                            );
                            None
                        } else {
                            tracing::info!(
                                "L2 response encryption disabled (self-hosted plaintext — TT_MASTER_KEY unset; set TT_REQUIRE_ENCRYPTED_CACHE=1 to refuse)"
                            );
                            Some(tt_cache::PostgresL2Cache::new(pool.clone()))
                        }
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "TT_MASTER_KEY invalid — L2 disabled (refusing to serve plaintext under a misconfigured key)");
                        None
                    }
                };
                if let Some(l2) = l2_with_codec {
                    state = state.with_l2(Arc::new(l2), embedder, None);
                    tracing::info!(
                        "L2 semantic cache enabled (pgvector + text-embedding-3-small; LRU-memoized embedder)"
                    );
                }
            }
            _ => tracing::warn!(
                "TT_L2_SEMANTIC_CACHE=1 but DATABASE_URL / TT_OPENAI_EMBED_KEY missing — L2 disabled"
            ),
        }
    }

    // L2 false-positive verify gate — opt-in via TT_L2_VERIFY=1 (research
    // Phase 2.2). Ambiguous-band hits are lexically verified before serving,
    // and judged in-band verdicts adapt the per-class threshold upward (never
    // below the 0.92 floor) to hold the FP rate at the route tolerance.
    // No-op (warn) when L2 itself is off. All knobs clamp to their documented
    // safe ranges inside `with_l2_verify`; malformed values fall back to the
    // defaults rather than failing boot (mirrors the TT_L2_SEMANTIC_CACHE
    // degradation pattern).
    if std::env::var("TT_L2_VERIFY").as_deref() == Ok("1") {
        if state.l2.is_some() {
            let parse_f32 = |key: &str, default: f32| {
                std::env::var(key)
                    .ok()
                    .and_then(|v| v.trim().parse::<f32>().ok())
                    .unwrap_or(default)
            };
            let parse_f64 = |key: &str, default: f64| {
                std::env::var(key)
                    .ok()
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .unwrap_or(default)
            };
            let epsilon = parse_f32("TT_L2_VERIFY_EPSILON", 0.02);
            let min_agreement = parse_f32(
                "TT_L2_VERIFY_MIN_AGREEMENT",
                tt_cache::DEFAULT_LEXICAL_MIN_AGREEMENT,
            );
            let tolerance_pct = parse_f64("TT_L2_FP_TOLERANCE_PCT", 1.0);
            let min_samples = std::env::var("TT_L2_FP_MIN_SAMPLES")
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or(20);
            let tuning = tt_cache::FpGateTuning::new(min_samples, 0.005);
            state = state.with_l2_verify(epsilon, min_agreement, tolerance_pct, tuning);
            tracing::info!(
                epsilon,
                min_agreement,
                tolerance_pct,
                min_samples,
                "L2 verify gate enabled (FP gate on ambiguous-band hits)"
            );
        } else {
            tracing::warn!(
                "TT_L2_VERIFY=1 but the L2 semantic cache is off — verify gate disabled"
            );
        }
    }

    // L2 volatility-class TTL — ON BY DEFAULT (P2). Volatile queries
    // (news/realtime/version-ish) get a shortened L2 TTL (shorten-only,
    // floor-bounded; explicit per-request TTLs always win). `with_l2` already
    // seeds the default config, so the work here is: honor the optional
    // multiplier/floor overrides, or disable entirely with
    // TT_L2_VOLATILITY_TTL=0. Default-on is safe because the lane is
    // shorten-only — a misclassification's worst case is an early re-dispatch
    // (a cache miss), never a stale answer.
    if state.l2.is_some() {
        if std::env::var("TT_L2_VOLATILITY_TTL").as_deref() == Ok("0") {
            state = state.without_l2_volatility_ttl();
            tracing::info!("L2 volatility-class TTL disabled (TT_L2_VOLATILITY_TTL=0)");
        } else {
            let default_cfg = tt_core::state::L2VolatilityTtl::default();
            let volatile_multiplier = std::env::var("TT_L2_VOLATILE_TTL_MULTIPLIER")
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .unwrap_or(default_cfg.volatile_multiplier);
            let floor_secs = std::env::var("TT_L2_VOLATILE_TTL_FLOOR_SECS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(default_cfg.floor_secs);
            state = state.with_l2_volatility_ttl(tt_core::state::L2VolatilityTtl {
                volatile_multiplier,
                floor_secs,
            });
            tracing::info!(
                volatile_multiplier,
                floor_secs,
                "L2 volatility-class TTL enabled (volatile entries expire sooner; default-on)"
            );
        }
    }

    // Routing store: Postgres when available. Reads the `routes` table that
    // the cloud dashboard writes (cloud schema migration 0002). Wrapped in
    // the 60s per-org cache so the chat hot path doesn't hit the DB on
    // every request — the dashboard surfaces this latency budget as
    // "routes refresh every ~60 seconds".
    if let Some(pool) = db_pool.as_ref() {
        let backing: Arc<dyn tt_routing::RoutingStore> =
            Arc::new(tt_routing::PostgresRoutingStore::new(pool.clone()));
        let routing_store = Arc::new(tt_routing::CachingRoutingStore::new(backing));
        state = state.with_routing_store(routing_store.clone());
        tracing::info!("routing store: Postgres-backed (60s per-org cache)");

        // Route-level netted savings read-side (GET /v1/routes/:id/savings).
        // Pure read-side aggregation over request_logs × quality_verdicts —
        // wiring it changes no request-path behavior. Without a DB pool the
        // endpoint keeps answering 503 (aggregation not configured).
        state = state.with_route_savings(Arc::new(
            tt_core::route_savings::PostgresRouteSavingsSource::new(pool.clone()),
        ));
        tracing::info!("route savings: Postgres-backed netting (GET /v1/routes/:id/savings)");

        // Tenant-facing spend read-side (GET /v1/spend) over request_logs +
        // org_budget_caps — read-only, no request-path behavior change. Without a
        // DB pool the endpoint keeps answering 503 (spend reporting not configured).
        state = state.with_spend_source(Arc::new(tt_core::spend::PostgresSpendSource::new(
            pool.clone(),
        )));
        tracing::info!("spend reporting: Postgres-backed (GET /v1/spend)");

        // Opt-in quality auto-pause evaluator. Doubly gated: the judge must
        // be enabled (TT_JUDGE_ENABLED → a persistent sink was wired above)
        // AND each route must set `then.auto_pause: true`. Appended AFTER the
        // persistent sink so the just-recorded verdict is already in the
        // durable window when the evaluator consults it. Without this wiring
        // a route's `auto_pause` flag validates but never fires.
        if judge_enabled {
            let window = Arc::new(tt_core::route_autopause::PgVerdictWindow::new(pool.clone()));
            state = state.with_route_auto_pause(Arc::new(
                tt_core::route_autopause::AutoPauseJudgeSink::new(routing_store, window),
            ));
            tracing::info!(
                "route auto-pause: evaluator wired (fires only on routes with auto_pause: true)"
            );
        }
    } else if std::env::var("TT_DOGFOOD_GROQ_ROUTING").as_deref() == Ok("1") {
        // Dogfood mode: seed an in-memory route that redirects short flagship
        // model prompts to Groq's llama-3.1-8b-instant for internal testing.
        let backing = Arc::new(tt_routing::InMemoryRoutingStore::new());
        backing.set_routes(
            tt_core::DOGFOOD_ORG_ID,
            vec![tt_routing::Route {
                paused: false,
                id: uuid::Uuid::now_v7(),
                name: "dogfood-short-prompts-to-groq".into(),
                priority: 100,
                enabled: true,
                when: tt_routing::RouteConditions {
                    model_in: vec![
                        "claude-sonnet-4-6".into(),
                        "claude-opus-4-7".into(),
                        "gpt-4o".into(),
                        "gpt-4-turbo".into(),
                    ],
                    input_tokens_lt: Some(200),
                    ..Default::default()
                },
                then: tt_routing::RouteAction {
                    workflow: None,
                    format_switch: None,
                    diff: false,
                    auto_pause: false,
                    pause_floor_pass_rate: None,
                    pause_min_verdicts: None,
                    minify_json: false,
                    reasoning_max_effort: None,
                    reasoning_budget_tokens: None,
                    agentic_budget: None,
                    target_model: Some("llama-3.1-8b-instant".into()),
                    fallbacks: Vec::new(),
                    disable_cache: false,
                    max_cost_usd: None,
                    flex: false,
                    batch: false,
                    compress: false,
                    doc_compaction: false,
                    document_lane: false,
                    content_compress: false,
                    canonicalize_tools: false,
                    redact: false,
                    traffic_pct: None,
                    shadow_model: None,
                    panel: None,
                },
            }],
        );
        let caching: Arc<dyn tt_routing::RoutingStore> = backing;
        state = state
            .with_routing_store(Arc::new(tt_routing::CachingRoutingStore::new(caching)))
            // SEC-6: dogfood must fail closed off a loopback bind — the resolved
            // `bind_ip` gates it so an accidentally-public dogfood gateway does
            // not route real traffic to the internal Groq lane.
            .with_dogfood_enabled_for_bind(bind_ip.is_loopback());
        tracing::info!(
            "dogfood routing: short prompts on flagship models → llama-3.1-8b-instant (Groq)"
        );
    } else {
        tracing::warn!("no DB pool; routing disabled (chat requests pass through unrouted)");
    }

    // Fusion panel kill-switch: off by default; set TT_PANEL_ENABLED=1
    // or TT_PANEL_ENABLED=true to enable. Panel requests are rejected with
    // `panel_disabled` (403) unless this is set — never a silent single-model
    // fallback.
    state = state.with_panel_enabled(tt_core::panel_enabled_from_env());
    state = state.with_panel_min_tier(tt_core::panel_min_tier_from_env());

    // Deterministic request-prefix normalization: off by default; set
    // TT_PREFIX_NORMALIZATION=1 to canonicalize tool definitions + system
    // text before cache-key derivation (deterministic-on-ingress, so warmed
    // prefixes keep hitting; see passes::prefix_normalizer for the full
    // contract). Off by default because tool order can matter to models.
    state = state.with_prefix_normalization(tt_core::prefix_normalization_from_env());

    // Start background catalogue refreshers (OpenRouter's dynamic `GET /models`
    // fetch). Best-effort + non-blocking: it refreshes once shortly after boot
    // and hourly thereafter, so the live 300+ model catalogue + per-model
    // pricing feed dispatch/cost. A failed fetch is logged and the provider
    // keeps serving its static baseline — this never delays startup or 5xxs a
    // request. No-op when OpenRouter is disabled (`TT_PROVIDERS`).
    state.spawn_background_refreshers();

    let app = tt_core::build_router(state);

    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("bind {bind} failed"))?;
    tracing::info!(addr = %bind, "gateway listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("server error")?;

    // REL-3: drain detached telemetry writes (request_logs/body capture) so a
    // rolling deploy / SIGTERM doesn't abandon billing rows. Bounded so a stuck
    // write can't hang shutdown.
    telemetry_tracker.close();
    match tokio::time::timeout(std::time::Duration::from_secs(30), telemetry_tracker.wait()).await {
        Ok(()) => tracing::info!("telemetry writes drained on shutdown"),
        Err(_) => tracing::error!("telemetry drain timed out; some writes may be lost"),
    }

    Ok(())
}

async fn shutdown_signal() {
    use tokio::signal;

    let ctrl_c = async {
        let _ = signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("shutdown: SIGINT"),
        _ = terminate => tracing::info!("shutdown: SIGTERM"),
    }
}

#[cfg(test)]
mod gateway_fail_closed_tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    const ANY: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    const PUBLIC: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7));

    #[test]
    fn hosted_redis_namespaces_isolate_apps_and_components() {
        assert_eq!(redis_namespace("tokentrimmer", "l1"), "tt:tokentrimmer:l1");
        assert_ne!(
            redis_namespace("tokentrimmer", "rate-limit"),
            redis_namespace("tokentrimmer-staging", "rate-limit")
        );
        assert_ne!(
            redis_namespace("tokentrimmer", "l1"),
            redis_namespace("tokentrimmer", "rate-limit")
        );
    }

    // -- startup-config matrix ------------------------------------------------

    #[tokio::test]
    async fn malformed_configured_database_fails_boot_instead_of_degrading() {
        let error = connect_configured_gateway_database(
            "not-a-postgres-url",
            std::time::Duration::from_millis(50),
        )
        .await
        .expect_err("configured database errors must be fatal");
        assert!(
            format!("{error:#}").contains("refusing to start without persistence"),
            "error should preserve the fail-closed boot reason: {error:#}"
        );
    }

    #[test]
    fn with_key_store_default_bind_is_unspecified_unchanged() {
        // DB-backed deployments keep today's 0.0.0.0 default.
        assert_eq!(resolve_gateway_bind(None, true, false).unwrap(), ANY);
    }

    #[test]
    fn with_key_store_explicit_non_loopback_allowed_without_opt_in() {
        assert_eq!(resolve_gateway_bind(Some(ANY), true, false).unwrap(), ANY);
        assert_eq!(
            resolve_gateway_bind(Some(PUBLIC), true, false).unwrap(),
            PUBLIC
        );
    }

    #[test]
    fn no_store_default_bind_falls_back_to_loopback() {
        // Dev mode (`tt gateway` with no DATABASE_URL) keeps working — on
        // loopback, where the unauthenticated gateway can't be reached from
        // the network.
        assert_eq!(resolve_gateway_bind(None, false, false).unwrap(), LOOPBACK);
    }

    #[test]
    fn no_store_explicit_loopback_allowed() {
        assert_eq!(
            resolve_gateway_bind(Some(LOOPBACK), false, false).unwrap(),
            LOOPBACK
        );
        let v6_lo = IpAddr::V6(Ipv6Addr::LOCALHOST);
        assert_eq!(
            resolve_gateway_bind(Some(v6_lo), false, false).unwrap(),
            v6_lo
        );
    }

    #[test]
    fn no_store_non_loopback_refused_with_actionable_error() {
        for ip in [ANY, PUBLIC, IpAddr::V6(Ipv6Addr::UNSPECIFIED)] {
            let err = resolve_gateway_bind(Some(ip), false, false)
                .expect_err("non-loopback bind without a key store must be refused");
            let msg = format!("{err:#}");
            assert!(
                msg.contains(ALLOW_UNAUTHENTICATED_PUBLIC_BIND_VAR),
                "error must name the opt-in env var: {msg}"
            );
            assert!(
                msg.contains("DATABASE_URL"),
                "error must point at the key-store fix: {msg}"
            );
            assert!(
                msg.contains("TT_BIND_ADDR"),
                "error must point at the loopback fix: {msg}"
            );
        }
    }

    #[test]
    fn no_store_non_loopback_allowed_with_explicit_opt_in() {
        assert_eq!(resolve_gateway_bind(Some(ANY), false, true).unwrap(), ANY);
        assert_eq!(
            resolve_gateway_bind(Some(PUBLIC), false, true).unwrap(),
            PUBLIC
        );
    }

    // -- credential-store wiring ------------------------------------------------

    /// Process-wide lock serializing the credential-wiring tests that mutate
    /// `TT_MASTER_KEY` / `OPENAI_API_KEY` so they can't race each other in the
    /// multi-threaded test runner. (Same pattern as the `routes::chat`
    /// credential tests in tt-core.)
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn no_db_pool_wires_no_credential_store() {
        // Without a key store nothing can verify callers, so the operator's
        // env provider keys (OPENAI_API_KEY, …) must be unreachable: no
        // credential store at all → the chat handler falls back to forwarding
        // the caller's own Bearer key upstream. The env-fallback opt-in makes
        // no difference without a DB pool — (c) no-DB dev mode is unchanged.
        assert!(build_credential_store(None, false).is_none());
        assert!(build_credential_store(None, true).is_none());
    }

    /// With a DB pool but a missing/bad `TT_MASTER_KEY`, the env-only dogfood
    /// store exists ONLY behind the explicit opt-in; by default the gateway
    /// fails closed with no credential store, so the operator's env keys are
    /// structurally unreachable.
    // The lock is held across awaits on purpose: only other test threads ever
    // contend it, so there is no deadlock risk (same pattern as tt-core's
    // credential tests).
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn bad_master_key_env_only_store_requires_opt_in() {
        let _guard = ENV_LOCK.lock().expect("env lock");
        std::env::remove_var("TT_MASTER_KEY"); // Postgres store init fails
        std::env::set_var("OPENAI_API_KEY", "sk-operator-env");

        // Lazy pool: never connected — the env-only store ignores it and the
        // fail-closed branch returns before any query.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .expect("lazy pool");

        // Default (no opt-in): NO store — env keys unreachable.
        let fail_closed = build_credential_store(Some(&pool), false);

        // Explicit opt-in: env-only store serves the operator's env key.
        let env_only = build_credential_store(Some(&pool), true).expect("env-only store");
        let got = env_only
            .get(uuid::Uuid::nil(), "openai")
            .await
            .expect("env get");

        // Clean up BEFORE asserting so a failed assert can't leak env state.
        std::env::remove_var("OPENAI_API_KEY");

        assert!(
            fail_closed.is_none(),
            "bad TT_MASTER_KEY without the opt-in must wire NO credential store"
        );
        let got = got.expect("opt-in env fallback must serve the env key");
        assert_eq!(got.api_key.expose(), "sk-operator-env");
    }

    /// BYO-only against a REAL Postgres: with a valid `TT_MASTER_KEY`,
    /// (a) the default wiring is Postgres-only — an org with no stored
    /// credential resolves NOTHING even though `OPENAI_API_KEY` is set in the
    /// process env (env never consulted); (b) the explicit opt-in chains the
    /// env fallback behind Postgres and serves it.
    ///
    /// Run with e.g.:
    /// `docker run -d --name tt-byo-pg -e POSTGRES_PASSWORD=tt -p 55432:5432 pgvector/pgvector:pg17`
    /// `TEST_DATABASE_URL=postgres://postgres:tt@localhost:55432/postgres cargo test -p tt-cli -- --include-ignored byo_only`
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL (Postgres; the test creates its own provider_credentials table) — run with --include-ignored"]
    async fn byo_only_db_wiring_env_fallback_gated_by_opt_in() {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .expect("connect TEST_DATABASE_URL");
        // The provider_credentials schema ships from the cloud repo's
        // migrations, not this OSS migrator — create the minimal shape the
        // store queries here.
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS provider_credentials (
                 id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
                 org_id uuid NOT NULL,
                 provider text NOT NULL,
                 label text NOT NULL DEFAULT '',
                 secret_enc bytea NOT NULL,
                 base_url text,
                 extra_headers jsonb NOT NULL DEFAULT '[]'::jsonb,
                 created_at timestamptz NOT NULL DEFAULT now(),
                 rotated_at timestamptz,
                 UNIQUE (org_id, provider)
               )"#,
        )
        .execute(&pool)
        .await
        .expect("create provider_credentials");

        let _guard = ENV_LOCK.lock().expect("env lock");
        std::env::set_var("TT_MASTER_KEY", hex::encode([7u8; 32]));
        std::env::set_var("OPENAI_API_KEY", "sk-operator-env");
        let org = uuid::Uuid::now_v7(); // fresh org: no stored credential

        // (a) Default: Postgres-only. Store miss → None; env NOT consulted.
        let byo_only = build_credential_store(Some(&pool), false).expect("postgres-only store");
        let got_default = byo_only.get(org, "openai").await.expect("pg get");

        // (b) Opt-in: env fallback chained behind Postgres serves the env key.
        let chained = build_credential_store(Some(&pool), true).expect("chained store");
        let got_opt_in = chained.get(org, "openai").await.expect("chained get");

        std::env::remove_var("TT_MASTER_KEY");
        std::env::remove_var("OPENAI_API_KEY");

        assert!(
            got_default.is_none(),
            "BYO-only default must NOT serve the operator's env key, got {:?}",
            got_default.map(|c| c.api_key.expose().to_string())
        );
        let got_opt_in = got_opt_in.expect("opt-in env fallback must serve the env key");
        assert_eq!(got_opt_in.api_key.expose(), "sk-operator-env");
    }
}

// ---------------------------------------------------------------------------
// Output format detection
// ---------------------------------------------------------------------------

fn parse_positive_u32(raw: &str) -> Result<u32, String> {
    let val: u32 = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid integer '{raw}' (expected positive integer >= 1)"))?;
    if val == 0 {
        return Err("--default-max-tokens must be >= 1".to_string());
    }
    Ok(val)
}

fn parse_positive_count(raw: &str) -> Result<u32, String> {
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

/// Output format for `tt inspect` findings (and markdown/JSON for `--cost-diff`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    Markdown,
    Json,
    /// SARIF 2.1.0 — only valid for `tt inspect` rule findings.
    Sarif,
    /// Self-contained HTML audit report — only valid for `tt inspect` rule findings.
    Html,
    /// Shields.io endpoint JSON badge — only valid for `tt inspect` rule findings.
    Badge,
    /// Inline SVG status badge — only valid for `tt inspect` rule findings.
    Svg,
    /// GitHub Actions workflow commands — only valid for `tt inspect` rule findings.
    Github,
    /// Grep/editor-friendly single-line compact format — only valid for `tt inspect` rule findings.
    Compact,
}

/// Infer the desired output format from the destination path.
///
/// Used by `--cost-diff` (which only emits Markdown or JSON); other extensions
/// here fall through to Markdown since cost-diff only emits Markdown or JSON.
fn output_format_for(output: Option<&str>) -> OutputFormat {
    match output {
        Some(p) if p.ends_with(".json") => OutputFormat::Json,
        _ => OutputFormat::Markdown,
    }
}

/// Decide, from the raw process args (before clap parsing), whether this is a
/// `tt inspect` invocation that writes machine-readable or LSP protocol frames
/// (`json`, `sarif`, `html`, `badge`, `svg`, or `tt inspect lsp`) to **stdout**
/// — i.e. with no `--output <file>` redirect.
///
/// Used to silence the startup tracing log line so it can't corrupt the
/// machine output or LSP JSON-RPC stream. Conservative by construction: a false
/// negative just leaves the (harmless-for-humans) log on stdout; it never
/// suppresses output.
///
/// `--cost-diff` / `--suggest-plan` are excluded — they don't honor `--format`
/// and never emit SARIF.
fn inspect_emits_machine_output_to_stdout<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    // args[0] is the binary; the subcommand is the first non-flag token.
    let non_flag: Vec<&String> = args
        .iter()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .collect();
    if non_flag.first().is_none_or(|sub| sub.as_str() != "inspect") {
        return false;
    }

    // `tt inspect lsp` speaks JSON-RPC 2.0 Content-Length framing on stdout,
    // `tt inspect init` prints clean scaffolding output, and `--list-rules` /
    // `--explain` print clean human or JSON output directly.
    if non_flag
        .get(1)
        .is_some_and(|arg| matches!(arg.as_str(), "lsp" | "init"))
        || args
            .iter()
            .any(|a| a == "--list-rules" || a == "--explain" || a.starts_with("--explain="))
    {
        return true;
    }

    // These modes ignore --format and never emit SARIF.
    if args
        .iter()
        .any(|a| a == "--cost-diff" || a == "--suggest-plan")
    {
        return false;
    }

    // Pull --format and --output values (supporting both `--flag val` and
    // `--flag=val`). Last occurrence wins, mirroring clap.
    let value_of = |flag: &str| -> Option<String> {
        let mut found = None;
        let mut it = args.iter().peekable();
        while let Some(a) = it.next() {
            if let Some(v) = a.strip_prefix(&format!("{flag}=")) {
                found = Some(v.to_string());
            } else if a == flag {
                if let Some(v) = it.next() {
                    found = Some(v.clone());
                }
            }
        }
        found
    };

    let format = value_of("--format");
    let output = value_of("--output");

    // Report goes to stdout iff there is no real --output file (absent or "-").
    let to_stdout = matches!(output.as_deref(), None | Some("") | Some("-"));
    if !to_stdout {
        return false;
    }

    // Machine-readable iff --format is json/sarif/html/badge/svg/github/gha/compact (path
    // inference is moot here since the report is going to stdout, not a file).
    matches!(
        format.as_deref().map(str::to_lowercase).as_deref(),
        Some("json")
            | Some("sarif")
            | Some("html")
            | Some("badge")
            | Some("svg")
            | Some("github")
            | Some("gha")
            | Some("compact")
    )
}

/// Decide, from the raw process args, whether this is one of the hidden
/// stdout-generator subcommands (`completions` / `man`) whose entire output is
/// machine-readable (a shell completion script / roff man page). Used, like
/// [`inspect_emits_machine_output_to_stdout`], to silence the startup tracing
/// log line so it can't be prepended to that output.
fn is_stdout_generator_subcommand<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    // The subcommand is the first non-flag token after the binary name.
    args.into_iter()
        .skip(1)
        .map(|s| s.as_ref().to_string())
        .find(|a| !a.starts_with('-'))
        .is_some_and(|sub| sub == "completions" || sub == "man")
}

/// Decide whether `tt audit verify --merkle[--index]` is the invocation: its
/// entire stdout payload is the machine-readable proof JSON, so the startup
/// tracing log line must be silenced exactly like the SARIF/man/completions
/// cases (a prepended log JSON line would break `> proof.json` consumers).
fn audit_verify_emits_merkle_to_stdout<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let non_flag: Vec<&String> = args
        .iter()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .collect();
    let is_audit_verify = matches!(non_flag.as_slice(), [sub, verify, ..] if sub.as_str() == "audit" && verify.as_str() == "verify");
    is_audit_verify
        && args
            .iter()
            .any(|a| a == "--merkle" || a == "--merkle-index")
}

/// Decide whether `tt proxy report` is being invoked: its stdout carries a
/// formatted table, markdown summary card, or JSON report, so startup tracing
/// JSON lines must be silenced unless `RUST_LOG` is explicitly set.
fn proxy_report_emits_to_stdout<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let non_flag: Vec<&String> = args
        .iter()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .collect();
    matches!(
        non_flag.as_slice(),
        [sub, action, ..] if sub.as_str() == "proxy" && matches!(action.as_str(), "report" | "status" | "env" | "run" | "analyze")
    )
}

/// Decide whether `tt mcp` is running over stdio (the default transport, and
/// not `tt mcp install`): stdio speaks line-delimited JSON-RPC on stdout, so
/// tracing JSON lines must never pollute stdout unless `RUST_LOG` is explicitly set.
fn mcp_runs_over_stdio<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let first_pos = args.iter().skip(1).find(|a| !a.starts_with('-'));
    if first_pos.is_none_or(|sub| sub != "mcp") {
        return false;
    }
    let second_pos = args.iter().skip(1).filter(|a| !a.starts_with('-')).nth(1);
    if second_pos.is_some_and(|a| a == "install") {
        return false;
    }
    let mut transport: Option<String> = None;
    let mut it = args.iter().skip(1).peekable();
    while let Some(a) = it.next() {
        if let Some(v) = a.strip_prefix("--transport=") {
            transport = Some(v.to_string());
        } else if a == "--transport" {
            if let Some(v) = it.next() {
                transport = Some(v.clone());
            }
        }
    }
    matches!(transport.as_deref(), None | Some("stdio"))
}

/// Resolve the `tt inspect` output format from an explicit `--format` value
/// (when set) and otherwise from the `--output` path extension.
///
/// Precedence: an explicit `--format` always wins. Accepted `--format` values
/// (case-insensitive): `md`/`markdown`, `json`, `sarif`, `html`, `badge`, `svg`.
/// An unrecognised value is an error so a typo never silently degrades to markdown.
fn inspect_output_format(
    format: Option<&str>,
    output: Option<&str>,
) -> anyhow::Result<OutputFormat> {
    if let Some(fmt) = format {
        return match fmt.trim().to_ascii_lowercase().as_str() {
            "md" | "markdown" => Ok(OutputFormat::Markdown),
            "json" => Ok(OutputFormat::Json),
            "sarif" => Ok(OutputFormat::Sarif),
            "html" => Ok(OutputFormat::Html),
            "badge" => Ok(OutputFormat::Badge),
            "svg" => Ok(OutputFormat::Svg),
            "github" | "gha" => Ok(OutputFormat::Github),
            "compact" => Ok(OutputFormat::Compact),
            other => anyhow::bail!(
                "unknown --format {other:?} (expected one of: md, json, sarif, html, badge, svg, github, compact)"
            ),
        };
    }
    Ok(match output {
        Some(p) if p.ends_with(".json") => OutputFormat::Json,
        Some(p) if p.ends_with(".sarif") => OutputFormat::Sarif,
        Some(p) if p.ends_with(".html") || p.ends_with(".htm") => OutputFormat::Html,
        Some(p) if p.ends_with(".svg") => OutputFormat::Svg,
        _ => OutputFormat::Markdown,
    })
}

// ---------------------------------------------------------------------------
// `tt inspect` implementation
// ---------------------------------------------------------------------------

/// Run the inspect engine against `path`, format the results, and either write
/// them to `output` or print to stdout.  Exits non-zero via [`anyhow::bail!`]
/// when any finding meets or exceeds `fail_on`.
#[allow(clippy::too_many_arguments)]
fn run_inspect(
    scope: tt_inspect_cli::config::ScanScope,
    path: &str,
    fail_on: Option<&str>,
    output: Option<&str>,
    format: Option<&str>,
    fix: bool,
    fix_dry_run: bool,
    default_max_tokens: Option<u32>,
    diff_target: Option<&tt_inspect_cli::git_diff::DiffTarget>,
    write_baseline: Option<&std::path::Path>,
    baseline_path: Option<&std::path::Path>,
    only: &[String],
    exclude: &[String],
    config_path: Option<&std::path::Path>,
    no_config: bool,
) -> anyhow::Result<()> {
    use tt_inspect_cli::baseline::{
        apply_baseline, build_baseline, load_baseline, resolve_baseline_root,
        write_baseline as persist_baseline,
    };
    use tt_inspect_cli::config::{load_for_paths, resolve_settings, CliOverrides, FailOn};
    use tt_inspect_cli::fix::{
        format_dry_run_output, format_fix_summary, sarif_fixes_from_report, FixMode, FixOptions,
    };
    use tt_inspect_cli::git_diff::{
        fix_paths_scoped_with_filter_and_ignore, scan_paths_scoped_with_filter_and_ignore,
        GitDiffScope,
    };
    use tt_inspect_core::Severity;

    let path_bufs = vec![PathBuf::from(path)];
    let out_format = inspect_output_format(format, output)?;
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

    if let Some(target_path) = write_baseline {
        let findings = scan_paths_scoped_with_filter_and_ignore(
            &path_bufs,
            diff_scope.as_ref(),
            rule_filter,
            path_ignore,
        );
        let root = resolve_baseline_root(&path_bufs);
        let snapshot = build_baseline(&findings, &root);
        persist_baseline(target_path, &snapshot)?;
        tt_cli::ui::note(&format!(
            "wrote baseline with {} finding(s) across {} unique fingerprint(s) to {}",
            findings.len(),
            snapshot.entries.len(),
            target_path.display()
        ));
        return Ok(());
    }

    let loaded_baseline = settings
        .baseline_path
        .as_deref()
        .map(load_baseline)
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
                    .map_err(|e| anyhow::anyhow!("failed to write diff preview to {p}: {e}"))?;
                tt_cli::ui::note(&format!("wrote dry-run diff preview to {p}"));
            }
            _ => {
                print!("{out_text}");
            }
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

    let findings = if let Some(ref baseline) = loaded_baseline {
        let root = resolve_baseline_root(&path_bufs);
        let filtered = apply_baseline(scanned_findings, baseline, &root);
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
            tt_cli::ui::note(&format!("wrote {} finding(s) to {p}", findings.len()));
        }
        _ => {
            print!("{formatted}");
        }
    }

    // Colored severity summary on stderr (the stdout report body stays plain).
    let count = |s: Severity| findings.iter().filter(|f| f.severity == s).count();
    let (c, h, m, l) = (
        count(Severity::Critical),
        count(Severity::High),
        count(Severity::Medium),
        count(Severity::Low),
    );
    if findings.is_empty() {
        tt_cli::ui::ok("Clean — no findings");
    } else if c > 0 {
        tt_cli::ui::error(&format!(
            "{} finding(s) · {c} critical · {h} high · {m} medium · {l} low",
            findings.len()
        ));
    } else {
        tt_cli::ui::warn(&format!(
            "{} finding(s) · {h} high · {m} medium · {l} low",
            findings.len()
        ));
    }
    let tips = tt_inspect_cli::explain::format_actionable_tips(&findings, fix);
    if !tips.is_empty() {
        eprint!("{tips}");
    }

    if let FailOn::Severity(fail_on_sev) = settings.fail_on {
        let above: Vec<_> = findings
            .iter()
            .filter(|f| settings.fail_on.triggers(f.severity))
            .collect();

        if !above.is_empty() {
            anyhow::bail!(
                "{} finding(s) at or above {:?} severity \
                 (use --fail-on none to disable gating)",
                above.len(),
                fail_on_sev,
            );
        }
    }

    Ok(())
}

/// Run `tt inspect --suggest-plan`: scan `path` for LLM model strings, generate
/// preview route suggestions for each unique model found, and emit a skeleton
/// [`tt_plan_core::PlanInput`] JSON with `proposed_routes` pre-filled.
///
/// Users write the output to a file (via `--output`), fill in `org_id` /
/// `requests` / `pricing`, then run `tt plan --input <file>` to replay.
async fn run_suggest_plan(
    path: &str,
    output: Option<&str>,
    from_db: bool,
    org: Option<&str>,
    window_days: i64,
) -> anyhow::Result<()> {
    use anyhow::Context;

    let json = if from_db {
        let url = std::env::var("DATABASE_URL")
            .ok()
            .filter(|s| !s.is_empty())
            .context(
                "--from-db requires DATABASE_URL (the gateway's Postgres connection string)",
            )?;
        let pool = tt_core::connect(&url, 4)
            .await
            .context("connect to DATABASE_URL")?;
        let until = chrono::Utc::now();
        // Clamp to [1, 100yr] so an absurd --window-days can't panic chrono's
        // TimeDelta on overflow, and a 0/negative window falls back to 1 day.
        let since = until - chrono::Duration::days(window_days.clamp(1, 36_500));
        let org_uuid = match org {
            Some(s) => Some(uuid::Uuid::parse_str(s).context("--org must be a UUID")?),
            None => None,
        };
        let (resolved_org, requests) =
            tt_cli::telemetry_window::fetch_window(&pool, org_uuid, since, until).await?;
        tt_cli::ui::note(&format!(
            "pulled {} request_logs rows for org {} ({}-day window)",
            requests.len(),
            resolved_org,
            window_days
        ));
        tt_cli::plan_suggest::build_plan_input_json_inner(
            path,
            resolved_org,
            &requests,
            since,
            until,
        )?
    } else {
        tt_cli::plan_suggest::build_plan_input_json(path)?
    };

    match output {
        Some(p) if !p.is_empty() && p != "-" => {
            std::fs::write(p, &json)
                .map_err(|e| anyhow::anyhow!("failed to write plan input to {p}: {e}"))?;
            let hint = if from_db {
                format!("wrote runnable plan-input to {p}  (then: tt plan --input {p})")
            } else {
                format!("wrote plan-input skeleton to {p}  (edit org_id + requests, then: tt plan --input {p})")
            };
            tt_cli::ui::note(&hint);
        }
        _ => {
            print!("{json}");
        }
    }

    Ok(())
}

/// Run `tt inspect --cost-diff`: estimate the projected per-call cost change of
/// LLM model identifiers added/removed between `base` and the working tree,
/// scoped to `path`. Output is markdown (default / `*.json` → JSON) suitable
/// for a GitHub check-run summary. With `fail_on_cost_increase`, exits non-zero
/// on a projected net increase so CI can gate. With `budget_file`, also exits
/// non-zero on any `.tokentrimmer/budgets.toml` violation.
fn run_cost_diff(
    path: &str,
    base: &str,
    output: Option<&str>,
    format: Option<&str>,
    fail_on_cost_increase: bool,
    budget_file: Option<&std::path::Path>,
    overrides: tt_inspect_cli::cost_diff::CostProfileOverrides,
) -> anyhow::Result<()> {
    use std::process::Command as ProcCommand;

    // `git diff <base> -- <path>` — the working tree vs the base ref. We feed
    // the unified-diff text to the pure analyzer, keeping git out of the core.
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

    // PROD-8: honor a per-repo token profile (`.tokentrimmer/cost-profile.toml`)
    // so the projected per-call cost reflects this repo's typical prompt size.
    // The profile lives at the git repo root, not the (possibly nested) scope
    // `path`; resolve it via `git rev-parse --show-toplevel`, falling back to
    // the scope path / cwd. `load_from_repo` is infallible — a missing or bad
    // file falls back to the default standard profile, never breaking the gate.
    let repo_root = ProcCommand::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim().to_string()))
        .unwrap_or_else(|| PathBuf::from(path));
    let profile =
        tt_cli::cost_diff::CostProfile::load_from_repo(&repo_root).with_overrides(overrides);

    let report = tt_cli::cost_diff::analyze_with_profile(&diff_text, &profile);

    // Budget gate (opt-in via --budget-file): per-glob `max_call_usd` ceilings +
    // a global `max_pr_delta_usd` cap. A pointed budget file is a money gate, so
    // a missing/malformed file is a hard error (load returns Err), and any
    // violation fails the check below.
    let (budget_violations, budget_warn_only) = match budget_file {
        Some(p) => {
            let budgets = tt_cli::budgets::BudgetFile::load(p)?;
            let warn_only = budgets.is_warn_only();
            (tt_cli::budgets::check(&report, &budgets), warn_only)
        }
        None => (Vec::new(), false),
    };

    let cost_diff_fmt = if let Some(fmt) = format {
        inspect_output_format(Some(fmt), output)?
    } else {
        output_format_for(output)
    };
    let formatted = match cost_diff_fmt {
        OutputFormat::Json => serde_json::to_string_pretty(&report)
            .unwrap_or_else(|e| format!("{{\"error\":\"serialize: {e}\"}}")),
        // Non-JSON findings formats are not cost-diff formats; `output_format_for`
        // never yields them, so cost-diff only ever produces markdown or JSON.
        OutputFormat::Markdown
        | OutputFormat::Sarif
        | OutputFormat::Html
        | OutputFormat::Badge
        | OutputFormat::Svg
        | OutputFormat::Github
        | OutputFormat::Compact => {
            let mut md = tt_cli::cost_diff::format_markdown_with_profile(&report, &profile);
            // Append any budget-violation section (empty string when none).
            md.push_str(&tt_cli::budgets::format_violations_with_mode(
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
            tt_cli::ui::note(&format!("wrote cost-diff report to {p}"));
        }
        _ => print!("{formatted}"),
    }

    if report.is_increase() {
        tt_cli::ui::warn(&format!(
            "Net +${:.6} per call projected",
            report.net_projected_usd
        ));
    } else if report.net_projected_usd < 0.0 {
        tt_cli::ui::ok(&format!(
            "Net −${:.6} per call projected",
            report.net_projected_usd.abs()
        ));
    } else {
        tt_cli::ui::note("No net per-call cost change projected.");
    }

    if !budget_violations.is_empty() {
        tt_cli::ui::warn(&format!(
            "{} budget violation(s) — see the report",
            budget_violations.len()
        ));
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

// ---------------------------------------------------------------------------
// `tt audit verify` implementation
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// `tt plan` — replay historical telemetry against a proposed config
// ---------------------------------------------------------------------------

/// Implement `tt plan`.
///
/// v1 reads a serialized [`tt_plan_core::PlanInput`] from a JSON file at
/// `--input`. The JSON-file interface is the universal offline path for CI
/// gates and developer experiments.
///
/// On `--apply`, writes the projected routes to the gateway's Postgres and
/// records a signed `plan.applied` audit entry; requires DATABASE_URL.
async fn run_plan(
    input: Option<&str>,
    output: Option<&str>,
    example: bool,
    apply: bool,
    yes: bool,
    emit_bundle: Option<&str>,
    attestation: Option<&str>,
) -> anyhow::Result<()> {
    use anyhow::Context;

    if example {
        print_plan_example();
        return Ok(());
    }
    let input_path = input.ok_or_else(|| {
        anyhow::anyhow!("usage: tt plan --input <plan_input.json>  (or --example)")
    })?;

    let raw = std::fs::read_to_string(input_path)
        .map_err(|e| anyhow::anyhow!("read {input_path}: {e}"))?;
    let plan_input: tt_plan_core::PlanInput =
        serde_json::from_str(&raw).map_err(|e| anyhow::anyhow!("parse {input_path}: {e}"))?;

    // Capture what the apply path needs before `plan_input` is consumed.
    let org_id = plan_input.org_id;
    let plan_id = plan_input.plan_id;
    let proposed = plan_input.proposed_routes.clone();
    // The bundle records the EXACT input the replay ran on; clone it before
    // `replay` consumes the original (only when we're actually emitting one).
    let bundle_input = emit_bundle.map(|_| plan_input.clone());

    let result =
        tt_plan_core::replay(plan_input).map_err(|e| anyhow::anyhow!("replay failed: {e}"))?;

    // Emit a portable reproduce-this-savings bundle when requested. This reuses
    // the exact `(plan_input, result)` pair above — nothing is recomputed — so
    // `tt verify-bundle` re-derives an identical `PlanResult` from the captured
    // input+seed+pricing.
    if let (Some(bundle_path), Some(input_snapshot)) = (emit_bundle, bundle_input) {
        let attestation_ref = match attestation {
            Some(chain) => Some(
                tt_cli::bundle::load_attestation_from_chain(std::path::Path::new(chain))
                    .with_context(|| format!("load attestation from {chain}"))?,
            ),
            None => None,
        };
        let bundle = tt_cli::bundle::new_bundle(input_snapshot, result.clone(), attestation_ref);
        tt_cli::bundle::write_bundle(std::path::Path::new(bundle_path), &bundle)?;
        tt_cli::ui::note(&format!(
            "wrote reproducible savings bundle to {bundle_path}  (verify: tt verify-bundle {bundle_path})"
        ));
    }

    let payload = match output {
        Some(p) if p.ends_with(".json") => serde_json::to_string_pretty(&result)?,
        _ => format_plan_text(&result),
    };

    match output {
        Some(p) if p != "-" => {
            std::fs::write(p, &payload)?;
            tt_cli::ui::note(&format!("wrote plan result to {p}"));
        }
        _ => {
            print!("{payload}");
        }
    }

    let agg = &result.aggregates;
    if agg.projected_savings_usd > 0.0 {
        tt_cli::ui::ok(&format!(
            "Projected savings ${:.4} ({:.1}%) · {} of {} requests rerouted",
            agg.projected_savings_usd,
            agg.projected_savings_pct,
            agg.requests_rerouted,
            result.sample_size
        ));
    } else {
        tt_cli::ui::note("No projected savings for this config.");
    }

    if apply {
        let url = std::env::var("DATABASE_URL")
            .ok()
            .filter(|s| !s.is_empty())
            .context(
                "tt plan --apply requires DATABASE_URL (the gateway's Postgres connection string)",
            )?;
        let pool = tt_core::connect(&url, 4)
            .await
            .context("connect to DATABASE_URL")?;
        let signing_key = tt_cli::local_audit::load_or_create_signing_key()?;
        let chain_path = std::path::Path::new(tt_cli::local_audit::DEFAULT_CHAIN_PATH);
        tt_cli::plan_apply::apply_routes(
            &pool,
            org_id,
            plan_id,
            &proposed,
            &result,
            yes,
            &signing_key,
            chain_path,
        )
        .await?;
    }

    Ok(())
}

/// Human-readable summary of a [`tt_plan_core::PlanResult`]. Mirrors the
/// shape of `docs/03-plan-replay-design.md` § "CLI output format".
fn format_plan_text(r: &tt_plan_core::PlanResult) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# TokenTrimmer Plan\n\nplan_id   : {}\norg_id    : {}\nwindow    : {} → {}\nsample    : {} requests\n\n",
        r.plan_id, r.org_id, r.window_start.to_rfc3339(), r.window_end.to_rfc3339(), r.sample_size
    ));
    let a = &r.aggregates;
    out.push_str("## Aggregates\n\n");
    out.push_str(&format!(
        "  baseline_cost    ${:.4}\n  projected_cost   ${:.4}\n  projected_savings ${:.4} ({:.1}%)\n",
        a.total_baseline_cost_usd, a.total_projected_cost_usd, a.projected_savings_usd, a.projected_savings_pct
    ));
    out.push_str(&format!(
        "  cache_hit_rate   {:.1}%\n  p50_latency      {:.0}ms\n  p95_latency      {:.0}ms\n",
        a.cache_hit_rate_projected * 100.0,
        a.p50_latency_ms_projected,
        a.p95_latency_ms_projected
    ));
    out.push_str(&format!(
        "  requests: {} rerouted, {} unchanged, {} unprice-able\n\n",
        a.requests_rerouted, a.requests_unchanged, a.requests_unprice_able
    ));

    let c = &r.confidence_intervals;
    out.push_str("## 95% confidence intervals\n\n");
    out.push_str(&format!(
        "  savings_usd     ${:.4} – ${:.4}\n  savings_pct     {:.1}% – {:.1}%\n  cache_hit_rate  {:.1}% – {:.1}%\n  p50_latency_ms  {:.0} – {:.0}\n  p95_latency_ms  {:.0} – {:.0}\n\n",
        c.savings_usd_95.0, c.savings_usd_95.1,
        c.savings_pct_95.0, c.savings_pct_95.1,
        c.cache_hit_rate_95.0 * 100.0, c.cache_hit_rate_95.1 * 100.0,
        c.p50_latency_ms_95.0, c.p50_latency_ms_95.1,
        c.p95_latency_ms_95.0, c.p95_latency_ms_95.1,
    ));

    if !a.l2_projections.is_empty() {
        out.push_str("## L2 semantic cache sweep\n\n");
        out.push_str("  threshold  hit_rate  hits/total  poisoning\n");
        for p in &a.l2_projections {
            out.push_str(&format!(
                "  {:>9.2}  {:>7.1}%  {}/{}  {}\n",
                p.threshold,
                p.projected_l2_hit_rate * 100.0,
                p.projected_l2_hits,
                p.total,
                p.poisoning_candidates
            ));
        }
        if a.l2_poisoning_candidates > 0 {
            out.push_str(&format!(
                "  ⚠ {} distinct cache-poisoning candidate(s) across the sweep (similar requests with divergent outcomes)\n",
                a.l2_poisoning_candidates
            ));
        }
        out.push('\n');
    }

    if !r.per_route_breakdown.is_empty() {
        out.push_str("## Per-route\n\n");
        for row in &r.per_route_breakdown {
            out.push_str(&format!(
                "  {} ({}): matched={} baseline=${:.4} projected=${:.4} saved=${:.4}\n",
                row.route_name,
                row.route_id,
                row.matched,
                row.baseline_cost_usd,
                row.projected_cost_usd,
                row.savings_usd
            ));
        }
        out.push('\n');
    }

    if !r.caveats.is_empty() {
        out.push_str("## Caveats\n\n");
        for c in &r.caveats {
            out.push_str(&format!("  - {c}\n"));
        }
    }

    out
}

/// Print a minimal example PlanInput to stdout. Users redirect to a file
/// and edit. Avoids the chicken-and-egg of "I want to try `tt plan` but
/// don't know the JSON shape".
fn plan_example_json() -> serde_json::Value {
    serde_json::json!({
        "plan_id": "00000000-0000-0000-0000-000000000001",
        "org_id":  "00000000-0000-0000-0000-000000000002",
        "window_start": "2026-05-01T00:00:00Z",
        "window_end":   "2026-05-08T00:00:00Z",
        "requests": [
            {
                "id": "00000000-0000-0000-0000-000000000010",
                "org_id": "00000000-0000-0000-0000-000000000002",
                "ts": "2026-05-01T12:00:00Z",
                "provider": "openai",
                "model": "gpt-4o",
                "input_tokens": 1000,
                "output_tokens": 200,
                "cached_tokens": 0,
                "cost_usd": 0.0045,
                "baseline_cost_usd": 0.0045,
                "cached": false,
                "cache_layer": null,
                "matched_route_id": null,
                "latency_ms": 800,
                "upstream_latency_ms": 750,
                "status": 200,
                "tag": null
            }
        ],
        "proposed_routes": [
            {
                "id": "00000000-0000-0000-0000-000000000099",
                "name": "cheap-for-short",
                "priority": 100,
                "enabled": true,
                "when": { "model_in": ["gpt-4o"], "input_tokens_lt": 2000 },
                "then": { "target_model": "gpt-4o-mini" }
            }
        ],
        "pricing": {
            "openai:gpt-4o-mini": {
                "input_per_million": 0.15,
                "output_per_million": 0.60,
                "cached_input_per_million": 0.075
            }
        },
        "config": {
            "l1_ttl_seconds": null,
            "l2_threshold_sweep": [0.85, 0.90, 0.92, 0.95],
            "l2_ttl_seconds": null
        },
        "seed": 42,
        "bootstrap_iterations": 1000
    })
}

fn print_plan_example() {
    println!(
        "{}",
        serde_json::to_string_pretty(&plan_example_json()).unwrap()
    );
}

#[cfg(test)]
mod sentry_scrub_tests {
    use super::*;
    use sentry::protocol::{Event, Exception, Frame, Request, Stacktrace};

    fn frame_with_var(var_name: &str, value: &str) -> Frame {
        let mut f = Frame::default();
        f.vars
            .insert(var_name.into(), serde_json::Value::String(value.into()));
        f
    }

    #[test]
    fn scrubs_request_headers_and_cookies() {
        let mut req = Request::default();
        req.headers
            .insert("authorization".into(), "Bearer tt_live_abc".into());
        req.headers
            .insert("Content-Type".into(), "application/json".into());
        req.cookies = Some("session=xyz".into());
        req.query_string = Some("api_key=foo".into());
        let event = Event {
            request: Some(req),
            ..Default::default()
        };
        let out = scrub_sensitive_event(event).unwrap();
        let r = out.request.unwrap();
        assert_eq!(r.headers.get("authorization").unwrap(), SCRUB_PLACEHOLDER);
        assert_eq!(r.headers.get("Content-Type").unwrap(), "application/json");
        assert!(r.cookies.is_none());
        assert!(r.query_string.is_none());
    }

    #[test]
    fn scrubs_exception_frame_locals() {
        let frame = frame_with_var("api_key", "sk-secret");
        let other = frame_with_var("user_id", "abc");
        let ex = Exception {
            ty: "panic".into(),
            value: Some("boom".into()),
            stacktrace: Some(Stacktrace {
                frames: vec![frame, other],
                ..Default::default()
            }),
            ..Default::default()
        };
        let event = Event {
            exception: vec![ex].into(),
            ..Default::default()
        };
        let out = scrub_sensitive_event(event).unwrap();
        let frames = &out.exception.values[0].stacktrace.as_ref().unwrap().frames;
        assert_eq!(
            frames[0].vars.get("api_key").unwrap(),
            &serde_json::Value::String(SCRUB_PLACEHOLDER.into())
        );
        assert_eq!(
            frames[1].vars.get("user_id").unwrap(),
            &serde_json::Value::String("abc".into())
        );
    }

    #[test]
    fn scrubs_extras_and_tags_by_name() {
        let mut event = Event::default();
        event.extra.insert(
            "TT_MASTER_KEY".into(),
            serde_json::Value::String("xyz".into()),
        );
        event
            .extra
            .insert("model".into(), serde_json::Value::String("gpt-4o".into()));
        event.tags.insert("bearer-prefix".into(), "tt_live".into());
        event.tags.insert("provider".into(), "openai".into());
        let out = scrub_sensitive_event(event).unwrap();
        assert_eq!(
            out.extra.get("TT_MASTER_KEY").unwrap(),
            &serde_json::Value::String(SCRUB_PLACEHOLDER.into())
        );
        assert_eq!(
            out.extra.get("model").unwrap(),
            &serde_json::Value::String("gpt-4o".into())
        );
        assert_eq!(out.tags.get("bearer-prefix").unwrap(), SCRUB_PLACEHOLDER);
        assert_eq!(out.tags.get("provider").unwrap(), "openai");
    }
}

#[cfg(test)]
mod plan_apply_tests {
    use super::*;
    use std::io::Write;

    fn example_input_file() -> tempfile::NamedTempFile {
        let mut f = tempfile::Builder::new()
            .suffix(".json")
            .tempfile()
            .expect("tempfile");
        f.write_all(
            serde_json::to_string(&plan_example_json())
                .unwrap()
                .as_bytes(),
        )
        .unwrap();
        f.flush().unwrap();
        f
    }

    /// `--apply` requires a Postgres connection string. With `DATABASE_URL`
    /// unset it must error (and mention `DATABASE_URL`) rather than silently
    /// treating the run as applied. The real apply path (with a live DB) is
    /// covered by the DB-integration tests on `tt_cli::plan_apply::apply_routes`.
    #[tokio::test]
    async fn apply_without_database_url_errors() {
        let input = example_input_file();
        let out = tempfile::Builder::new().suffix(".json").tempfile().unwrap();

        // Ensure DATABASE_URL is absent for the duration of this test, then
        // restore whatever was there before.
        let saved = std::env::var("DATABASE_URL").ok();
        std::env::remove_var("DATABASE_URL");

        let res = run_plan(
            input.path().to_str(),
            out.path().to_str(),
            false,
            true,  // --apply
            false, // --yes
            None,  // --emit-bundle
            None,  // --attestation
        )
        .await;

        if let Some(v) = saved {
            std::env::set_var("DATABASE_URL", v);
        }

        let err = res.expect_err("--apply without DATABASE_URL must error");
        assert!(
            err.to_string().contains("DATABASE_URL"),
            "error should mention DATABASE_URL: {err}"
        );
    }

    /// The same projection WITHOUT `--apply` succeeds (exit 0) and touches no DB.
    #[tokio::test]
    async fn plan_without_apply_succeeds() {
        let input = example_input_file();
        let out = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
        run_plan(
            input.path().to_str(),
            out.path().to_str(),
            false,
            false, // --apply
            false, // --yes
            None,  // --emit-bundle
            None,  // --attestation
        )
        .await
        .expect("projection without --apply should succeed");
    }
}

#[cfg(test)]
mod hosted_telemetry_wiring_tests {
    #[test]
    fn database_startup_installs_aggregate_and_panel_leg_writers_together() {
        let source = include_str!("main.rs");
        let block = source
            .split("// Request + panel-leg telemetry writers:")
            .nth(1)
            .and_then(|rest| rest.split("// Encrypted body capture:").next())
            .expect("hosted telemetry startup block");
        let aggregate_builder = ["with", "request", "log", "writer"].join("_");
        let leg_builder = ["with", "panel", "leg", "writer"].join("_");
        let leg_writer = ["Postgres", "Panel", "Leg", "Writer"].join("");

        assert!(
            block.contains(&aggregate_builder),
            "database startup must install the aggregate request writer"
        );
        assert!(
            block.contains(&leg_builder) && block.contains(&leg_writer),
            "database startup must install the Postgres panel-leg writer beside the aggregate writer"
        );
    }
}

#[cfg(test)]
mod inspect_format_tests {
    use super::{
        audit_verify_emits_merkle_to_stdout, inspect_emits_machine_output_to_stdout,
        inspect_output_format, is_stdout_generator_subcommand, OutputFormat,
    };

    fn argv(s: &str) -> Vec<String> {
        std::iter::once("tt".to_string())
            .chain(s.split_whitespace().map(str::to_string))
            .collect()
    }

    #[test]
    fn explicit_format_overrides_output_extension() {
        // --format wins over the .json path inference.
        assert!(matches!(
            inspect_output_format(Some("sarif"), Some("out.json")).unwrap(),
            OutputFormat::Sarif
        ));
        assert!(matches!(
            inspect_output_format(Some("md"), Some("out.json")).unwrap(),
            OutputFormat::Markdown
        ));
        assert!(matches!(
            inspect_output_format(Some("json"), None).unwrap(),
            OutputFormat::Json
        ));
        assert!(matches!(
            inspect_output_format(Some("html"), None).unwrap(),
            OutputFormat::Html
        ));
        assert!(matches!(
            inspect_output_format(Some("badge"), None).unwrap(),
            OutputFormat::Badge
        ));
        assert!(matches!(
            inspect_output_format(Some("svg"), None).unwrap(),
            OutputFormat::Svg
        ));
    }

    #[test]
    fn output_extension_infers_format_when_no_explicit_flag() {
        assert!(matches!(
            inspect_output_format(None, Some("results.sarif")).unwrap(),
            OutputFormat::Sarif
        ));
        assert!(matches!(
            inspect_output_format(None, Some("findings.json")).unwrap(),
            OutputFormat::Json
        ));
        assert!(matches!(
            inspect_output_format(None, Some("audit.html")).unwrap(),
            OutputFormat::Html
        ));
        assert!(matches!(
            inspect_output_format(None, Some("badge.svg")).unwrap(),
            OutputFormat::Svg
        ));
        assert!(matches!(
            inspect_output_format(None, Some("report.md")).unwrap(),
            OutputFormat::Markdown
        ));
        assert!(matches!(
            inspect_output_format(None, None).unwrap(),
            OutputFormat::Markdown
        ));
    }

    #[test]
    fn unknown_format_is_an_error() {
        assert!(inspect_output_format(Some("xml"), None).is_err());
    }

    #[test]
    fn detects_machine_output_to_stdout() {
        // sarif/json/html/badge/svg to stdout (no --output) + `inspect lsp` → silence logs.
        assert!(inspect_emits_machine_output_to_stdout(argv(
            "inspect . --format sarif"
        )));
        assert!(inspect_emits_machine_output_to_stdout(argv(
            "inspect . --format=json"
        )));
        assert!(inspect_emits_machine_output_to_stdout(argv(
            "inspect . --format html"
        )));
        assert!(inspect_emits_machine_output_to_stdout(argv(
            "inspect . --format badge"
        )));
        assert!(inspect_emits_machine_output_to_stdout(argv(
            "inspect . --format svg"
        )));
        assert!(inspect_emits_machine_output_to_stdout(argv(
            "inspect . --format sarif --output -"
        )));
        assert!(inspect_emits_machine_output_to_stdout(argv("inspect lsp")));
    }

    #[test]
    fn ignores_when_not_inspect_or_not_machine_or_to_file() {
        // Not inspect.
        assert!(!inspect_emits_machine_output_to_stdout(argv(
            "plan --example"
        )));
        // Markdown / default → log line is harmless.
        assert!(!inspect_emits_machine_output_to_stdout(argv("inspect .")));
        assert!(!inspect_emits_machine_output_to_stdout(argv(
            "inspect . --format md"
        )));
        // Redirected to a real file → stdout is free for the log line.
        assert!(!inspect_emits_machine_output_to_stdout(argv(
            "inspect . --format sarif --output results.sarif"
        )));
        // cost-diff / suggest-plan never emit SARIF.
        assert!(!inspect_emits_machine_output_to_stdout(argv(
            "inspect . --cost-diff --format json"
        )));
    }

    #[test]
    fn detects_stdout_generator_subcommands() {
        // completions / man write machine output to stdout → silence logs.
        assert!(is_stdout_generator_subcommand(argv("completions bash")));
        assert!(is_stdout_generator_subcommand(argv("man")));
        // A leading global flag before the subcommand is skipped.
        assert!(is_stdout_generator_subcommand(argv("--no-color man")));
        // Other subcommands (and no subcommand) are not generators.
        assert!(!is_stdout_generator_subcommand(argv("inspect .")));
        assert!(!is_stdout_generator_subcommand(argv("chat")));
        assert!(!is_stdout_generator_subcommand(argv("")));
    }

    #[test]
    fn detects_audit_verify_merkle_stdout() {
        // `tt audit verify --merkle[...]` emits the proof JSON to stdout →
        // silence the startup tracing log line so it can't prepend to it.
        assert!(audit_verify_emits_merkle_to_stdout(argv(
            "audit verify --merkle .claude/AUDIT-CHAIN.jsonl"
        )));
        assert!(audit_verify_emits_merkle_to_stdout(argv(
            "audit verify --merkle-index 2 --key key.hex chain.jsonl"
        )));
        assert!(audit_verify_emits_merkle_to_stdout(argv(
            "--no-color audit verify --merkle"
        )));
        // Plain verify (human output) and other commands don't.
        assert!(!audit_verify_emits_merkle_to_stdout(argv(
            "audit verify chain.jsonl --key k.hex"
        )));
        assert!(!audit_verify_emits_merkle_to_stdout(argv("audit verify")));
        assert!(!audit_verify_emits_merkle_to_stdout(argv(
            "inspect . --format json"
        )));
    }
}

/// README ↔ COMMAND_GROUPS parity gate (drift check): every command named in
/// the `tt help` groups string must have a row in the README's CLI table.
/// Adding a CLI command without documenting it fails `cargo test`.
#[cfg(test)]
mod readme_command_parity {
    use super::COMMAND_GROUPS;

    /// Command names from the group lines (`Run  gateway, proxy, …`).
    fn group_commands() -> Vec<String> {
        COMMAND_GROUPS
            .lines()
            .filter_map(|l| l.trim_start().split_once("  "))
            .flat_map(|(_, rest)| rest.split(','))
            .map(|c| c.trim().to_string())
            .filter(|c| {
                // Command ids are alphanumeric + dashes only; this drops any
                // leading-capture artifacts rather than false-failing on them.
                !c.is_empty() && c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
            })
            .collect()
    }

    /// The `tt <command>` token appears in the README table either alone
    /// (`` `tt gateway` ``), with a subcommand (`` `tt agent run` ``), or
    /// grouped on one row (`` `tt login` / `logout` / `whoami` ``).
    fn readme_lists_command(readme: &str, cmd: &str) -> bool {
        let alone = format!("`tt {cmd}`");
        let with_sub = format!("`tt {cmd} ");
        let slashed = format!("`{cmd}`");
        readme.contains(&alone) || readme.contains(&with_sub) || readme.contains(&slashed)
    }

    #[test]
    fn readme_cli_table_covers_every_shipped_command() {
        let readme = include_str!("../../../README.md");
        let missing: Vec<String> = group_commands()
            .into_iter()
            .filter(|cmd| !readme_lists_command(readme, cmd))
            .collect();
        assert!(
            missing.is_empty(),
            "README.md command table is missing rows for: {missing:?} — keep it \
             in sync with COMMAND_GROUPS in crates/cli/src/main.rs (this test \
             is the drift gate)."
        );
    }
}

/// S11: the hosted gateway must be able to refuse plaintext cached responses.
/// The `TT_REQUIRE_ENCRYPTED_CACHE` guard and the hosted manifest setting
/// must stay synchronized: removing either breaks the hosted encryption
/// posture without a test failure.
#[cfg(test)]
mod encrypted_cache_posture_tests {
    /// The function must reference the documented env var and parse the
    /// documented values ("1", "true", case-insensitive).
    #[test]
    fn require_encrypted_cache_reads_the_documented_env_var() {
        let main = include_str!("main.rs");
        assert!(
            main.contains("TT_REQUIRE_ENCRYPTED_CACHE"),
            "the encrypted-cache guard must use TT_REQUIRE_ENCRYPTED_CACHE"
        );
        // Both the L1 and L2 plaintext branches must check the guard.
        assert!(
            main.contains("L1 cache disabled: TT_REQUIRE_ENCRYPTED_CACHE"),
            "L1 plaintext must be gated by TT_REQUIRE_ENCRYPTED_CACHE"
        );
        assert!(
            main.contains("L2 cache disabled: TT_REQUIRE_ENCRYPTED_CACHE"),
            "L2 plaintext must be gated by TT_REQUIRE_ENCRYPTED_CACHE"
        );
    }

    /// The hosted manifest must set TT_REQUIRE_ENCRYPTED_CACHE so the
    /// deployed gateway refuses plaintext when TT_MASTER_KEY is missing.
    #[test]
    fn hosted_gateway_manifest_sets_encrypted_cache_flag() {
        let fly = include_str!("../../../fly.toml");
        assert!(
            fly.contains("TT_REQUIRE_ENCRYPTED_CACHE = \"true\""),
            "fly.toml must set TT_REQUIRE_ENCRYPTED_CACHE=true for the hosted role"
        );
    }
}

#[cfg(test)]
mod proxy_cli_flag_tests {
    use super::*;
    use tt_cli::proxy::config::validate_session_budget_usd;

    #[test]
    fn proxy_parses_session_budget_and_enforce_flags() {
        let cli = Cli::try_parse_from([
            "tt",
            "--no-color",
            "proxy",
            "--mode",
            "bypass",
            "--session-budget-usd",
            "5.0",
            "--enforce-session-budget",
        ])
        .expect("valid proxy budget flags must parse");
        assert!(cli.no_color);
        match cli.command {
            Command::Proxy {
                session_budget_usd,
                enforce_session_budget,
                ..
            } => {
                assert_eq!(session_budget_usd, Some(5.0));
                assert!(enforce_session_budget);
                assert!(validate_session_budget_usd(session_budget_usd.unwrap()).is_ok());
            }
            _ => panic!("expected Command::Proxy"),
        }
    }

    #[test]
    fn proxy_rejects_enforce_without_session_budget() {
        let err = Cli::try_parse_from(["tt", "proxy", "--enforce-session-budget"])
            .err()
            .expect("--enforce-session-budget without --session-budget-usd must fail");
        let rendered = err.to_string();
        assert!(
            rendered.contains("--session-budget-usd"),
            "expected requires error mentioning --session-budget-usd, got:\n{rendered}"
        );
    }

    #[test]
    fn proxy_rejects_non_positive_or_non_finite_session_budget() {
        for raw in ["0", "0.0", "-2.5", "NaN", "inf", "-inf"] {
            let cli = Cli::try_parse_from(["tt", "proxy", &format!("--session-budget-usd={raw}")])
                .expect("clap parses numeric f64 literal before semantic validation");
            match cli.command {
                Command::Proxy {
                    session_budget_usd: Some(val),
                    ..
                } => {
                    assert!(
                        validate_session_budget_usd(val).is_err(),
                        "budget {raw} ({val}) must be rejected"
                    );
                }
                _ => panic!("expected Command::Proxy with Some(budget)"),
            }
        }
    }
}

#[cfg(test)]
mod mcp_install_cli_flag_tests {
    use super::*;
    use tt_cli::mcp_install::McpClient;

    fn parse_install_client(client_flag: &str) -> McpClientArg {
        let cli = Cli::try_parse_from(["tt", "mcp", "install", "--client", client_flag])
            .unwrap_or_else(|e| panic!("failed to parse --client {client_flag}: {e}"));
        match cli.command {
            Command::Mcp {
                action: Some(McpAction::Install { client, .. }),
                ..
            } => client,
            _ => panic!("expected Command::Mcp install"),
        }
    }

    #[test]
    fn mcp_install_parses_codex_vscode_windsurf_and_all() {
        let codex = parse_install_client("codex");
        assert_eq!(codex, McpClientArg::Codex);
        assert_eq!(codex.expand(), vec![McpClient::Codex]);

        let vscode_alias = parse_install_client("vscode");
        assert_eq!(vscode_alias, McpClientArg::VsCode);
        assert_eq!(vscode_alias.expand(), vec![McpClient::VsCode]);

        let vscode_kebab = parse_install_client("vs-code");
        assert_eq!(vscode_kebab, McpClientArg::VsCode);

        let windsurf = parse_install_client("windsurf");
        assert_eq!(windsurf, McpClientArg::Windsurf);
        assert_eq!(windsurf.expand(), vec![McpClient::Windsurf]);

        let all = parse_install_client("all");
        assert_eq!(all, McpClientArg::All);
        assert_eq!(
            all.expand(),
            vec![
                McpClient::ClaudeDesktop,
                McpClient::ClaudeCode,
                McpClient::Cursor,
                McpClient::Codex,
                McpClient::VsCode,
                McpClient::Windsurf,
            ]
        );
    }

    #[test]
    fn proxy_parses_report_subcommand_and_upstream_gemini_flag() {
        let report_cli = Cli::try_parse_from([
            "tt",
            "proxy",
            "report",
            "--days",
            "30",
            "--today",
            "--format",
            "markdown",
            "--session-log",
            "/tmp/tt-sessions",
        ])
        .expect("proxy report flags must parse");
        match report_cli.command {
            Command::Proxy {
                action:
                    Some(ProxyAction::Report {
                        days,
                        today,
                        format,
                        output,
                        session_log,
                    }),
                ..
            } => {
                assert_eq!(days, 30);
                assert!(today);
                assert_eq!(format, tt_cli::proxy::report::ReportFormat::Markdown);
                assert!(output.is_none());
                assert_eq!(
                    session_log.as_deref(),
                    Some(std::path::Path::new("/tmp/tt-sessions"))
                );
            }
            _ => panic!("expected Command::Proxy Report"),
        }

        let html_report_cli = Cli::try_parse_from([
            "tt",
            "proxy",
            "report",
            "--format",
            "html",
            "--output",
            "/tmp/tt-proxy-report.html",
        ])
        .expect("proxy report html flags must parse");
        match html_report_cli.command {
            Command::Proxy {
                action: Some(ProxyAction::Report { format, output, .. }),
                ..
            } => {
                assert_eq!(format, tt_cli::proxy::report::ReportFormat::Html);
                assert_eq!(
                    output.as_deref(),
                    Some(std::path::Path::new("/tmp/tt-proxy-report.html"))
                );
            }
            _ => panic!("expected Command::Proxy Report HTML"),
        }

        let gem_cli = Cli::try_parse_from([
            "tt",
            "proxy",
            "--mode",
            "bypass",
            "--upstream-gemini",
            "http://127.0.0.1:4000",
            "--show-prefix-diff",
        ])
        .expect("proxy --upstream-gemini --show-prefix-diff must parse");
        match gem_cli.command {
            Command::Proxy {
                upstream_gemini,
                show_prefix_diff,
                action: None,
                ..
            } => {
                assert_eq!(upstream_gemini.as_deref(), Some("http://127.0.0.1:4000"));
                assert!(show_prefix_diff);
            }
            _ => panic!("expected Command::Proxy listener"),
        }
    }

    #[test]
    fn mcp_parses_local_only_flag_and_stdout_silencing_helpers() {
        let cli = Cli::try_parse_from(["tt", "mcp", "--local-only"])
            .expect("tt mcp --local-only must parse");
        match cli.command {
            Command::Mcp {
                local_only,
                action: None,
                ..
            } => assert!(local_only),
            _ => panic!("expected Command::Mcp"),
        }

        assert!(proxy_report_emits_to_stdout([
            "tt", "proxy", "report", "--format", "json"
        ]));
        assert!(proxy_report_emits_to_stdout([
            "tt",
            "proxy",
            "status",
            "--format",
            "statusline"
        ]));
        assert!(proxy_report_emits_to_stdout(["tt", "proxy", "status"]));
        assert!(!proxy_report_emits_to_stdout([
            "tt", "proxy", "--mode", "bypass"
        ]));
        assert!(mcp_runs_over_stdio(["tt", "mcp", "--local-only"]));
        assert!(!mcp_runs_over_stdio(["tt", "mcp", "--transport", "http"]));
        assert!(!mcp_runs_over_stdio([
            "tt", "mcp", "install", "--client", "cursor"
        ]));
    }

    #[test]
    fn proxy_status_and_inspect_v010_flags_parse_cleanly() {
        let status_cli = Cli::try_parse_from([
            "tt",
            "proxy",
            "status",
            "--port",
            "41234",
            "--host",
            "localhost",
            "--format",
            "json",
        ])
        .expect("tt proxy status flags must parse");
        match status_cli.command {
            Command::Proxy {
                action: Some(ProxyAction::Status { port, host, format }),
                ..
            } => {
                assert_eq!(port, 41234);
                assert_eq!(host, "localhost");
                assert_eq!(format, tt_cli::proxy::status::StatusFormat::Json);
            }
            _ => panic!("expected Command::Proxy Status"),
        }

        let wb_cli = Cli::try_parse_from(["tt", "inspect", ".", "--write-baseline"])
            .expect("tt inspect --write-baseline must parse with default path");
        match wb_cli.command {
            Command::Inspect { write_baseline, .. } => {
                assert_eq!(
                    write_baseline.as_deref(),
                    Some(std::path::Path::new(
                        tt_inspect_cli::baseline::DEFAULT_BASELINE_PATH
                    ))
                );
            }
            _ => panic!("expected Command::Inspect"),
        }

        let cd_cli = Cli::try_parse_from([
            "tt",
            "inspect",
            "--cost-diff",
            "--input-tokens",
            "4000",
            "--output-tokens",
            "800",
            "--turns",
            "6",
            "--cache-hit-rate",
            "0.85",
        ])
        .expect("tt inspect --cost-diff multi-turn flags must parse");
        match cd_cli.command {
            Command::Inspect {
                cost_diff,
                input_tokens,
                output_tokens,
                turns,
                cache_hit_rate,
                ..
            } => {
                assert!(cost_diff);
                assert_eq!(input_tokens, Some(4000));
                assert_eq!(output_tokens, Some(800));
                assert_eq!(turns, Some(6));
                assert_eq!(cache_hit_rate, Some(0.85));
            }
            _ => panic!("expected Command::Inspect"),
        }
    }

    #[test]
    fn proxy_env_and_inspect_v011_flags_parse_cleanly() {
        let env_cli = Cli::try_parse_from([
            "tt", "proxy", "env", "--shell", "zsh", "--port", "41234", "--unset",
        ])
        .expect("tt proxy env flags must parse");
        match env_cli.command {
            Command::Proxy {
                action:
                    Some(ProxyAction::Env {
                        shell,
                        port,
                        host,
                        unset,
                    }),
                ..
            } => {
                assert_eq!(shell, tt_cli::proxy::env::EnvShell::Zsh);
                assert_eq!(port, 41234);
                assert_eq!(host, tt_cli::proxy::env::DEFAULT_ENV_HOST);
                assert!(unset);
            }
            _ => panic!("expected Command::Proxy Env"),
        }
        assert!(proxy_report_emits_to_stdout(["tt", "proxy", "env"]));
        assert!(inspect_emits_machine_output_to_stdout([
            "tt",
            "inspect",
            "--list-rules"
        ]));
        assert!(inspect_emits_machine_output_to_stdout([
            "tt",
            "inspect",
            "--explain",
            "model-deprecated"
        ]));

        let filter_cli = Cli::try_parse_from([
            "tt",
            "inspect",
            ".",
            "--only",
            "model-deprecated,cache-non-deterministic-tools",
            "--exclude",
            "output-no-max-tokens",
        ])
        .expect("tt inspect --only / --exclude flags must parse");
        match filter_cli.command {
            Command::Inspect { only, exclude, .. } => {
                assert_eq!(
                    only,
                    vec![
                        "model-deprecated".to_string(),
                        "cache-non-deterministic-tools".to_string()
                    ]
                );
                assert_eq!(exclude, vec!["output-no-max-tokens".to_string()]);
            }
            _ => panic!("expected Command::Inspect"),
        }

        let list_cli = Cli::try_parse_from([
            "tt",
            "inspect",
            "--list-rules",
            "--autofix-only",
            "--category",
            "Prompt Cache",
        ])
        .expect("tt inspect --list-rules flags must parse");
        match list_cli.command {
            Command::Inspect {
                list_rules,
                autofix_only,
                category,
                ..
            } => {
                assert!(list_rules);
                assert!(autofix_only);
                assert_eq!(category.as_deref(), Some("Prompt Cache"));
            }
            _ => panic!("expected Command::Inspect"),
        }
    }

    #[test]
    fn proxy_run_canonicalize_tools_and_inspect_config_formats_parse_cleanly() {
        let proxy_canon = Cli::try_parse_from(["tt", "proxy", "--canonicalize-tools"])
            .expect("tt proxy --canonicalize-tools must parse");
        match proxy_canon.command {
            Command::Proxy {
                canonicalize_tools,
                action: None,
                ..
            } => assert!(canonicalize_tools),
            _ => panic!("expected Command::Proxy listener"),
        }

        let run_defaults = Cli::try_parse_from(["tt", "proxy", "run", "--", "claude", "--print"])
            .expect("tt proxy run defaults must parse");
        match run_defaults.command {
            Command::Proxy {
                action:
                    Some(ProxyAction::Run {
                        budget,
                        enforce_budget,
                        mode,
                        show_prefix_diff,
                        canonicalize_tools,
                        port,
                        command,
                        ..
                    }),
                ..
            } => {
                assert!(budget.is_none());
                assert!(!enforce_budget);
                assert!(mode.is_none());
                assert!(!show_prefix_diff);
                assert!(!canonicalize_tools);
                assert_eq!(port, 0);
                assert_eq!(command, vec!["claude".to_string(), "--print".to_string()]);
            }
            _ => panic!("expected Command::Proxy Run"),
        }

        let run_full = Cli::try_parse_from([
            "tt",
            "proxy",
            "run",
            "--budget",
            "2.50",
            "--enforce-budget",
            "--mode",
            "bypass",
            "--show-prefix-diff",
            "--canonicalize-tools",
            "--port",
            "0",
            "--",
            "python3",
            "-c",
            "print(1)",
        ])
        .expect("tt proxy run full flags must parse");
        match run_full.command {
            Command::Proxy {
                action:
                    Some(ProxyAction::Run {
                        budget,
                        enforce_budget,
                        mode,
                        show_prefix_diff,
                        canonicalize_tools,
                        port,
                        command,
                        ..
                    }),
                ..
            } => {
                assert_eq!(budget, Some(2.50));
                assert!(enforce_budget);
                assert_eq!(mode, Some(tt_cli::proxy::config::Mode::Bypass));
                assert!(show_prefix_diff);
                assert!(canonicalize_tools);
                assert_eq!(port, 0);
                assert_eq!(command, vec!["python3", "-c", "print(1)"]);
            }
            _ => panic!("expected Command::Proxy Run"),
        }

        // `tt proxy run` silences startup stdout tracing so child stdout stays pristine.
        assert!(proxy_report_emits_to_stdout([
            "tt", "proxy", "run", "--", "echo", "hi"
        ]));

        // `tt inspect` config + github/gha/compact formats.
        let insp = Cli::try_parse_from([
            "tt",
            "inspect",
            ".",
            "--config",
            "custom.toml",
            "--format",
            "gha",
            "--fail-on",
            "none",
        ])
        .expect("tt inspect --config --format gha must parse");
        match insp.command {
            Command::Inspect {
                config,
                no_config,
                format,
                fail_on,
                ..
            } => {
                assert_eq!(config.as_deref(), Some(std::path::Path::new("custom.toml")));
                assert!(!no_config);
                assert_eq!(format.as_deref(), Some("gha"));
                assert_eq!(fail_on.as_deref(), Some("none"));
            }
            _ => panic!("expected Command::Inspect"),
        }

        assert_eq!(
            inspect_output_format(Some("github"), None).unwrap(),
            OutputFormat::Github
        );
        assert_eq!(
            inspect_output_format(Some("gha"), None).unwrap(),
            OutputFormat::Github
        );
        assert_eq!(
            inspect_output_format(Some("compact"), None).unwrap(),
            OutputFormat::Compact
        );
        assert!(inspect_emits_machine_output_to_stdout([
            "tt", "inspect", ".", "--format", "github"
        ]));
        assert!(inspect_emits_machine_output_to_stdout([
            "tt", "inspect", ".", "--format", "gha"
        ]));
        assert!(inspect_emits_machine_output_to_stdout([
            "tt", "inspect", ".", "--format", "compact"
        ]));
        assert!(inspect_emits_machine_output_to_stdout([
            "tt",
            "inspect",
            "init",
            "--dry-run"
        ]));
        assert!(proxy_report_emits_to_stdout([
            "tt",
            "proxy",
            "analyze",
            "/tmp/trace.jsonl",
            "--format",
            "json"
        ]));
    }

    #[test]
    fn wave16_proxy_trace_analyze_and_inspect_init_flags_parse_cleanly() {
        let proxy_trace = Cli::try_parse_from([
            "tt",
            "proxy",
            "--mode",
            "bypass",
            "--trace-out",
            "/tmp/live.jsonl",
        ])
        .expect("tt proxy --trace-out must parse");
        match proxy_trace.command {
            Command::Proxy {
                trace_out,
                action: None,
                ..
            } => {
                assert_eq!(
                    trace_out.as_deref(),
                    Some(std::path::Path::new("/tmp/live.jsonl"))
                );
            }
            _ => panic!("expected Command::Proxy listener"),
        }

        let run_trace = Cli::try_parse_from([
            "tt",
            "proxy",
            "run",
            "--trace-out",
            "/tmp/run.jsonl",
            "--summary-json",
            "/tmp/summary.json",
            "--",
            "true",
        ])
        .expect("tt proxy run --trace-out --summary-json must parse");
        match run_trace.command {
            Command::Proxy {
                action:
                    Some(ProxyAction::Run {
                        trace_out,
                        summary_json,
                        command,
                        ..
                    }),
                ..
            } => {
                assert_eq!(
                    trace_out.as_deref(),
                    Some(std::path::Path::new("/tmp/run.jsonl"))
                );
                assert_eq!(
                    summary_json.as_deref(),
                    Some(std::path::Path::new("/tmp/summary.json"))
                );
                assert_eq!(command, vec!["true".to_string()]);
            }
            _ => panic!("expected Command::Proxy Run"),
        }

        let analyze_cli = Cli::try_parse_from([
            "tt",
            "proxy",
            "analyze",
            "/tmp/run.jsonl",
            "--format",
            "markdown",
            "--max-cost-usd",
            "1.5",
            "--fail-on-thrash",
        ])
        .expect("tt proxy analyze flags must parse");
        match analyze_cli.command {
            Command::Proxy {
                action:
                    Some(ProxyAction::Analyze {
                        trace_path,
                        format,
                        max_cost_usd,
                        fail_on_thrash,
                    }),
                ..
            } => {
                assert_eq!(trace_path, std::path::PathBuf::from("/tmp/run.jsonl"));
                assert_eq!(format, tt_cli::proxy::analyze::AnalyzeFormat::Markdown);
                assert_eq!(max_cost_usd, Some(1.5));
                assert!(fail_on_thrash);
            }
            _ => panic!("expected Command::Proxy Analyze"),
        }

        // `tt inspect init` pre-dispatch parity (including global `--no-color`).
        let init_raw: Vec<String> = [
            "tt",
            "--no-color",
            "inspect",
            "init",
            "--provider",
            "anthropic",
            "--annotations-only",
            "--advisory",
            "--dry-run",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let init_argv = inspect_init_argv_if_requested(&init_raw).expect("must match inspect init");
        let parsed = InspectInitArgs::try_parse_from(init_argv).expect("init args parse");
        assert!(parsed.no_color);
        assert!(parsed.annotations_only);
        assert!(parsed.advisory);
        assert!(parsed.dry_run);
        let opts = tt_inspect_cli::init::InitOptions::from(&parsed);
        assert_eq!(
            opts.provider,
            tt_inspect_cli::init::ProviderChoice::Anthropic
        );
        assert!(opts.annotations_only);
        assert!(opts.advisory);
        assert!(opts.dry_run);
    }
}
