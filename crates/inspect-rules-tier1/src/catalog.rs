//! Plain-English 45-rule catalog and validated [`RuleFilter`] for Tier-1
//! TokenTrimmer Inspect rules.
//!
//! Shared as the single source of truth across `tt-inspect`, `tt inspect`,
//! `tt-inspect lsp`, and the `tt mcp` server (`explain_rule` / `inspect_diff`).

use std::collections::HashSet;

use serde::Serialize;
use tt_inspect_core::{Rule, Severity};

use crate::all_rules;

/// Base documentation URL for individual Inspect rule reference pages.
pub const RULE_DOCS_BASE_URL: &str = "https://tokentrimmer.com/inspect";

/// Canonical plain-English rule categories in display order.
pub const RULE_CATEGORIES: &[&str] = &[
    "Prompt Cache",
    "Agent Loops",
    "Model Routing",
    "Output Limits",
    "Repo Config",
];

const LANGS_CODE: &[&str] = &["python", "typescript", "javascript"];
const LANGS_JS_TS: &[&str] = &["typescript", "javascript"];
const LANGS_MARKDOWN: &[&str] = &["markdown"];
const LANGS_ALL: &[&str] = &["python", "typescript", "javascript", "markdown"];

/// Plain-English metadata describing a single shipped Tier-1 Inspect rule.
#[derive(Debug, Clone, Serialize)]
pub struct RuleMetadata {
    pub id: &'static str,
    pub title: &'static str,
    pub category: &'static str,
    pub severity: Severity,
    pub languages: &'static [&'static str],
    pub autofixable: bool,
    pub autofix_note: Option<&'static str>,
    pub what_it_catches: &'static str,
    pub why_it_costs_money: &'static str,
    pub how_to_fix: &'static str,
}

impl RuleMetadata {
    /// Documentation page URL for this rule.
    #[must_use]
    pub fn docs_url(&self) -> String {
        format!("{RULE_DOCS_BASE_URL}/{}", self.id)
    }

    /// Exact CLI preview command scoped to this rule.
    #[must_use]
    pub fn cli_command(&self) -> String {
        format!("tt-inspect . --only {} --fix-dry-run", self.id)
    }
}

/// Deterministic catalog of all 45 shipped Tier-1 static-analysis rules,
/// grouped by category and ordered by severity then rule ID.
const RULE_CATALOG: &[RuleMetadata] = &[
    // -----------------------------------------------------------------------
    // Prompt Cache (21 rules)
    // -----------------------------------------------------------------------
    RuleMetadata {
        id: "cache-anthropic-ttl-order-invalid",
        title: "Anthropic Cache TTL Order Invalid",
        category: "Prompt Cache",
        severity: Severity::Critical,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "Anthropic calls where a shorter 5m (or default) cache_control block appears before a 1h cache_control block in prefix order (tools, then system, then messages).",
        why_it_costs_money: "Anthropic requires cache TTLs to stay monotonically non-increasing across the prompt prefix. Putting a 5m block before a 1h block causes HTTP 400 request failures or invalidates long-lived cache prefixes, forcing retries and full-price cache rebuilds.",
        how_to_fix: "Promote earlier cache_control breakpoints to ttl=\"1h\" (or keep every breakpoint on 5m), or run `tt-inspect . --only cache-anthropic-ttl-order-invalid --fix`.",
    },
    RuleMetadata {
        id: "cache-anthropic-breakpoint-overflow",
        title: "Anthropic Cache Breakpoint Overflow",
        category: "Prompt Cache",
        severity: Severity::High,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "Anthropic messages.create or messages.stream calls that declare more than 4 cache_control breakpoints in a single request.",
        why_it_costs_money: "Anthropic enforces a hard limit of 4 cache_control blocks per request and rejects calls with more than 4 with HTTP 400. Failed requests trigger retry loops and prevent prompt caching from working at all.",
        how_to_fix: "Keep at most 4 cache_control breakpoints (typically static tools, static system prompt, and the last 1 to 2 conversation turns), or run `tt-inspect . --only cache-anthropic-breakpoint-overflow --fix`.",
    },
    RuleMetadata {
        id: "cache-anthropic-prompt-cache-missing",
        title: "Anthropic System Prompt Not Cached",
        category: "Prompt Cache",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "Anthropic calls that send a fixed system prompt long enough to cache, in a file that never sets cache_control. The prompt can be written inline or held in a constant.",
        why_it_costs_money: "Without cache_control, Anthropic bills the whole system prompt at full input price on every call. Cached reads cost 10% of that. Writing the cache costs 25% extra, so it pays off from the second call within five minutes.",
        how_to_fix: "If the call runs more than once every five minutes, add cache_control: { type: \"ephemeral\" } to the system block, or run `tt-inspect . --only cache-anthropic-prompt-cache-missing --fix`.",
    },
    RuleMetadata {
        id: "cache-openai-volatile-prompt-cache-key",
        title: "Volatile OpenAI Prompt Cache Key",
        category: "Prompt Cache",
        severity: Severity::High,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "OpenAI requests whose prompt_cache_key contains a value that is new every time: a generated ID, the current time, or a request ID.",
        why_it_costs_money: "OpenAI keeps cached prompts separate by key. When the key never repeats, no request can reuse another's cached prefix, so repeated instructions are not read at the lower cached price.",
        how_to_fix: "Use a key that repeats, such as the prompt's name and version (\"support-triage-v1\") or a user or conversation ID, or run `tt-inspect . --only cache-openai-volatile-prompt-cache-key --fix`.",
    },
    RuleMetadata {
        id: "lib-anthropic-sdk-no-cache-control",
        title: "Anthropic SDK File Missing cache_control",
        category: "Prompt Cache",
        severity: Severity::High,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "Source files that import the Anthropic SDK and call messages.create but never set cache_control anywhere in the file.",
        why_it_costs_money: "Anthropic prompt caching is opt-in. Leaving cache_control out of an Anthropic integration means every repeated system instruction and tool schema is billed at full input rate instead of up to 90% off.",
        how_to_fix: "Add cache_control: { type: \"ephemeral\" } to your static system block or final tool definition, or run `tt-inspect . --only lib-anthropic-sdk-no-cache-control --fix`.",
    },
    RuleMetadata {
        id: "prompt-bloated-system",
        title: "Bloated System Prompt",
        category: "Prompt Cache",
        severity: Severity::High,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "Inline system prompts exceeding roughly 4,000 tokens of static instructions or boilerplate.",
        why_it_costs_money: "Every extra thousand tokens in the system prompt is sent on every request and every cache miss, inflating baseline input costs and leaving less room for conversation context.",
        how_to_fix: "Trim redundant instructions, move rarely needed reference material into on-demand tools or retrieval, and enable prompt caching on the remaining static prefix.",
    },
    RuleMetadata {
        id: "cache-anthropic-below-min-tokens",
        title: "Anthropic Cache Prefix Below Minimum Tokens",
        category: "Prompt Cache",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "Anthropic cache_control markers on fixed text that is clearly shorter than the model's minimum: 512 tokens for Claude 5.5 and most Claude 5 models, and 1,024 to 4,096 for older ones.",
        why_it_costs_money: "Anthropic ignores the marker without an error, so every call pays full input price while the code looks cached.",
        how_to_fix: "Remove the marker, or move it after enough fixed text (tools, instructions, reference documents) to reach the model's minimum.",
    },
    RuleMetadata {
        id: "cache-anthropic-tools-not-cached",
        title: "Anthropic Tool Definitions Not Cached",
        category: "Prompt Cache",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "Anthropic messages.create calls that pass a tools array without any cache_control breakpoint in the call site.",
        why_it_costs_money: "JSON tool schemas often add hundreds or thousands of input tokens on every agent turn. Caching the tools prefix cuts that repeated input cost by up to 90%.",
        how_to_fix: "Add cache_control: { type: \"ephemeral\" } to the last tool in the tools array, or run `tt-inspect . --only cache-anthropic-tools-not-cached --fix`.",
    },
    RuleMetadata {
        id: "cache-gemini-context-cache-missing",
        title: "Gemini Context Cache Missing",
        category: "Prompt Cache",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "Google Gemini generate_content or chats.create calls sending a large inline system_instruction or prompt (>= 2,000 characters) without referencing cached_content.",
        why_it_costs_money: "Resending a large static instruction or reference corpus inline on every Gemini request bills the full input token rate each time instead of discounted context-cache read tokens.",
        how_to_fix: "Create a reusable CachedContent object with a bounded TTL (for example 3600s) and pass its name via cached_content / cachedContent on repeated calls.",
    },
    RuleMetadata {
        id: "cache-non-deterministic-tools",
        title: "Non-Deterministic Tool Ordering",
        category: "Prompt Cache",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "OpenAI or Anthropic calls where the tools list is built from unsorted dict/set iteration, per-turn filtering, or conditional spreads that change order between turns.",
        why_it_costs_money: "Prompt caches match exact byte prefixes starting with tools. Even reordering two tool definitions invalidates the entire downstream cache prefix and forces full-price reprocessing of every token after it.",
        how_to_fix: "Sort tool definitions deterministically by tool name before passing them to the SDK, or run `tt-inspect . --only cache-non-deterministic-tools --fix`.",
    },
    RuleMetadata {
        id: "cache-openai-prompt-cache-eligible",
        title: "OpenAI Large Prefix Cache Eligible",
        category: "Prompt Cache",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "OpenAI chat completion calls with a long static system prompt (>= 1,024 estimated tokens) that is eligible for automatic prefix caching.",
        why_it_costs_money: "OpenAI discounts cached input tokens by 50% to 90%, but only when the leading prefix stays identical across calls. Any accidental churn or missing cache routing key leaves those savings on the table.",
        how_to_fix: "Keep static instructions and tools at the very start of the prompt, place dynamic user data at the end, and set a stable prompt_cache_key.",
    },
    RuleMetadata {
        id: "cache-openai-prompt-cache-retention-eligible",
        title: "OpenAI 24h Cache Retention Eligible",
        category: "Prompt Cache",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "OpenAI calls targeting gpt-4.1, gpt-5, or gpt-6 models with a large static system prompt (>= 4,096 tokens) that omit prompt_cache_retention.",
        why_it_costs_money: "OpenAI's default in-memory cache evicts idle prefixes after roughly 5 to 10 minutes. Setting prompt_cache_retention=\"24h\" keeps large static prefixes warm for up to 24 hours at zero extra write fee, preventing repeated cold misses.",
        how_to_fix: "Set prompt_cache_retention=\"24h\" on the request, or run `tt-inspect . --only cache-openai-prompt-cache-retention-eligible --fix`.",
    },
    RuleMetadata {
        id: "gemini-cached-content-excessive-ttl",
        title: "Gemini CachedContent Excessive or Missing TTL",
        category: "Prompt Cache",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "Google Gemini caches.create or CachedContent.create calls that omit ttl/expire_time or set a literal TTL longer than 1 hour (3600s).",
        why_it_costs_money: "Gemini bills hourly storage fees per million cached tokens for the entire TTL window even when nobody sends a request. Long or unbounded TTLs quietly run up idle storage charges overnight.",
        how_to_fix: "Set an explicit bounded ttl such as \"3600s\" (1 hour) matched to your session window, or run `tt-inspect . --only gemini-cached-content-excessive-ttl --fix`.",
    },
    RuleMetadata {
        id: "inline-data-offload-candidate",
        title: "Large Inline Data Dump in Prompt",
        category: "Prompt Cache",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "Large CSV, TSV, log, or JSON blobs pasted inline as string literals inside LLM message calls.",
        why_it_costs_money: "Pasting raw tabular or log dumps directly into prompt text re-bills thousands of low-signal tokens on every call and degrades model focus compared to querying or summarizing the data in code first.",
        how_to_fix: "Offload bulk data to a deterministic script, SQL/query tool, or pre-aggregated summary and pass only the compact result to the LLM.",
    },
    RuleMetadata {
        id: "mcp-tool-schema-bloat",
        title: "Bloated Inline Tool / MCP Schemas",
        category: "Prompt Cache",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "LLM calls passing 12 or more inline tool definitions or more than 8,000 characters of inline tool schemas without caching or dynamic tool filtering.",
        why_it_costs_money: "Large MCP and tool registries silently add thousands of input tokens to every single turn, even when the user only needs one or two tools.",
        how_to_fix: "Trim verbose tool descriptions, load only task-relevant tools per step, and add prompt caching (such as Anthropic cache_control) on the static tool prefix.",
    },
    RuleMetadata {
        id: "mcp-unfiltered-list-tools-passthrough",
        title: "Unfiltered MCP list_tools() Passthrough",
        category: "Prompt Cache",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "LLM calls passing tools directly from an MCP client's list_tools() or listTools() response without filtering, slicing, or selecting relevant tools.",
        why_it_costs_money: "Forwarding every tool exposed by an MCP server injects thousands of schema tokens into every turn and churns the tool prefix whenever server tools change, eroding prompt-cache savings and tool accuracy.",
        how_to_fix: "Filter MCP tools through an explicit allowlist or task-scoped tool selector before passing them to the LLM, and keep the selected tool list sorted deterministically.",
    },
    RuleMetadata {
        id: "prompt-dynamic-prefix-breaks-cache",
        title: "Changing Value Breaks Prompt Cache",
        category: "Prompt Cache",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "System prompts containing the current time or a random value ahead of an Anthropic cache_control marker, or ahead of 1,024 or more tokens of fixed OpenAI instructions. Dates without a time are fine: they change once a day.",
        why_it_costs_money: "Prompt caches match from the first character. Text after a value that changes on every request is never read from the cache at the lower price, and Anthropic and newer OpenAI models also charge 25% extra to write it.",
        how_to_fix: "Move the changing value into the user message, or into an Anthropic system block after the marked one. On OpenAI models before GPT-5.6, the end of the system prompt also works, and `--fix` makes that change.",
    },
    RuleMetadata {
        id: "prompt-verbose-few-shot",
        title: "Verbose Few-Shot Examples in Prompt",
        category: "Prompt Cache",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "Prompts where inline few-shot examples take up more than half of a long system prompt.",
        why_it_costs_money: "Oversized example blocks inflate input token counts on every request and multiply cost across multi-turn conversations, often without improving accuracy beyond 2 or 3 concise examples.",
        how_to_fix: "Keep 2 to 3 compact, representative examples, remove repetitive phrasing, or retrieve only the closest example per query.",
    },
    RuleMetadata {
        id: "prompt-volatile-in-system-prompt",
        title: "Volatile Token Inside System Prompt",
        category: "Prompt Cache",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "A timestamp, UUID, random token, or current-time call embedded anywhere inside a system prompt template.",
        why_it_costs_money: "Any changing token inside a cached system prompt invalidates everything from that point onward on every request, forcing full-price input billing and extra cache-write fees.",
        how_to_fix: "Split the static instructions into a cached block and move the volatile value into an uncached trailing block or user message, or run `tt-inspect . --only prompt-volatile-in-system-prompt --fix`.",
    },
    RuleMetadata {
        id: "vercel-ai-anthropic-cache-missing",
        title: "Vercel AI SDK Anthropic Cache Missing",
        category: "Prompt Cache",
        severity: Severity::Medium,
        languages: LANGS_JS_TS,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "Vercel AI SDK generateText or streamText calls using @ai-sdk/anthropic with a large static system prompt (>= 4,096 chars) or inline tools and no Anthropic cacheControl option.",
        why_it_costs_money: "Vercel AI SDK does not enable Anthropic prompt caching automatically. Without providerOptions.anthropic.cacheControl, every call pays full input price for repeated system prompts and tools.",
        how_to_fix: "Pass providerOptions: { anthropic: { cacheControl: { type: \"ephemeral\" } } } on the call, or run `tt-inspect . --only vercel-ai-anthropic-cache-missing --fix`.",
    },
    RuleMetadata {
        id: "cache-openai-prompt-cache-key-missing",
        title: "OpenAI Prompt Cache Key Missing",
        category: "Prompt Cache",
        severity: Severity::Low,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "OpenAI chat.completions.create or responses.create calls carrying a repeated system prompt or tool definitions without setting prompt_cache_key.",
        why_it_costs_money: "Under concurrent traffic, OpenAI can route identical prefixes to different servers unless they share a stable prompt_cache_key, lowering cache hit rates and increasing full-price input tokens.",
        how_to_fix: "Add a stable, static prompt_cache_key string for this prompt family, or run `tt-inspect . --only cache-openai-prompt-cache-key-missing --fix`.",
    },
    // -----------------------------------------------------------------------
    // Agent Loops (7 rules)
    // -----------------------------------------------------------------------
    RuleMetadata {
        id: "agent-no-termination-condition",
        title: "Agent Loop Without Termination Cap",
        category: "Agent Loops",
        severity: Severity::Critical,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "Infinite loops (such as while True or unbounded iterators) calling an LLM or tool dispatcher without an explicit iteration ceiling or break guard.",
        why_it_costs_money: "A stuck tool call or confused model inside an unbounded loop can execute hundreds of back-to-back LLM calls with growing conversation context, burning hundreds of dollars in minutes.",
        how_to_fix: "Enforce a hard max_iterations counter (for example, 10 to 25 steps), track cumulative token or dollar spend, and exit cleanly when the limit is reached.",
    },
    RuleMetadata {
        id: "agent-runaway-loop-tripwire",
        title: "Agent Loop Missing Retry / Repeat Tripwire",
        category: "Agent Loops",
        severity: Severity::High,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "Agent tool execution or retry loops that can repeat identical tool calls or cycle through errors without backoff, duplicate detection, or a step budget.",
        why_it_costs_money: "When a tool fails deterministically, an agent without a repeat tripwire retries the same call over and over while appending every error trace to the prompt, compounding token spend on every turn.",
        how_to_fix: "Add a max-step cap, exponential backoff on transient errors, and a circuit breaker that stops or escalates after repeated identical tool calls or consecutive failures.",
    },
    RuleMetadata {
        id: "agent-sdk-unbounded-turns-or-budget",
        title: "Agent SDK Unbounded Turns or Spend Budget",
        category: "Agent Loops",
        severity: Severity::High,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "Claude Agent SDK ClaudeAgentOptions/query, OpenAI Agents SDK Runner.run/run, and CrewAI Agent calls that omit turn/iteration/budget caps or set excessive literal limits (> 50 turns or > 25 CrewAI iterations).",
        why_it_costs_money: "Autonomous agent runners replay the growing conversation transcript on every turn. Without a turn ceiling or dollar budget cap, a single stuck task can execute dozens of full-context calls and run up steep unexpected bills.",
        how_to_fix: "Set an explicit turn and budget bound such as max_turns/maxTurns <= 50 (plus max_budget_usd/maxBudgetUsd on Claude Agent SDK) or max_iter <= 25 on CrewAI Agent.",
    },
    RuleMetadata {
        id: "conversation-unbounded-history",
        title: "Unbounded Conversation History",
        category: "Agent Loops",
        severity: Severity::High,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "Message history arrays that append every turn without trimming, slicing, or summarizing older turns.",
        why_it_costs_money: "Resending the full growing transcript makes session input cost grow quadratically with turn count: a 40-turn session can cost more than 10x a bounded sliding window.",
        how_to_fix: "Apply a sliding window (for example keeping the system prompt plus the last N turns) or summarize older turns into a compact running state.",
    },
    RuleMetadata {
        id: "langgraph-recursion-limit-unbounded",
        title: "LangGraph / AgentExecutor Unbounded Steps",
        category: "Agent Loops",
        severity: Severity::High,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "LangGraph invoke/stream calls with recursion_limit > 50, or LangChain AgentExecutor instantiations missing max_iterations / maxIterations.",
        why_it_costs_money: "Excessive or missing step limits allow graph cycles and tool-calling agents to spin for dozens of full-context LLM calls when a task stalls, multiplying per-run spend.",
        how_to_fix: "Cap LangGraph recursion_limit to <= 25 and set AgentExecutor max_iterations=15 (or maxIterations: 15), or run `tt-inspect . --only langgraph-recursion-limit-unbounded --fix`.",
    },
    RuleMetadata {
        id: "openai-responses-unbounded-tool-calls",
        title: "OpenAI Responses API Unbounded Tool Calls",
        category: "Agent Loops",
        severity: Severity::High,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "OpenAI responses.create calls passing non-empty tools without max_tool_calls (or with nullish or literal max_tool_calls > 25).",
        why_it_costs_money: "Built-in and function tools in the OpenAI Responses API can chain many sequential tool calls inside one request, multiplying billed tool fees and growing input context on every step.",
        how_to_fix: "Set an explicit max_tool_calls ceiling (such as max_tool_calls=10 or <= 25), or run `tt-inspect . --only openai-responses-unbounded-tool-calls --fix`.",
    },
    RuleMetadata {
        id: "vercel-ai-unbounded-tool-steps",
        title: "Vercel AI SDK Unbounded Tool Steps",
        category: "Agent Loops",
        severity: Severity::High,
        languages: LANGS_JS_TS,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "Vercel AI SDK generateText or streamText calls passing tools without maxSteps/stopWhen, or setting literal maxSteps > 25.",
        why_it_costs_money: "Unbounded or overly high multi-step tool loops can chain dozens of LLM calls in a single user request, multiplying input and output token spend unexpectedly.",
        how_to_fix: "Set an explicit maxSteps cap (such as maxSteps: 10) or a stopWhen condition, or run `tt-inspect . --only vercel-ai-unbounded-tool-steps --fix`.",
    },
    // -----------------------------------------------------------------------
    // Model Routing (8 rules)
    // -----------------------------------------------------------------------
    RuleMetadata {
        id: "anthropic-effort-max-or-high",
        title: "Anthropic Effort Set to High or Max",
        category: "Model Routing",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "Anthropic messages.create, messages.stream, or beta.messages.create calls setting inline output_config.effort to \"high\" or \"max\".",
        why_it_costs_money: "High and max effort levels tell Claude to spend far more internal reasoning and output tokens on every request, raising per-call output bills and tail latency even for routine prompts.",
        how_to_fix: "Lower output_config.effort to \"medium\" (or \"low\" for straightforward tasks) unless benchmarks show high or max effort is necessary, or run `tt-inspect . --only anthropic-effort-max-or-high --fix`.",
    },
    RuleMetadata {
        id: "model-deprecated",
        title: "Model Shut Down or Retiring",
        category: "Model Routing",
        severity: Severity::High,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "Calls whose model argument is an OpenAI, Anthropic, or Google model that the vendor has shut down or given a shutdown date. Files that use another endpoint (Azure, Bedrock, Vertex, a proxy) are skipped.",
        why_it_costs_money: "The vendor rejects requests to a model from its shutdown date, so the call fails until the name is changed. Models that still work today are reported as medium severity with the date they stop.",
        how_to_fix: "Move to a current model and check your prompts against it, or run `tt-inspect . --only model-deprecated --fix` to change the name. Current OpenAI models limit tool calls on Chat Completions, so calls that pass tools usually need the Responses API as well.",
    },
    RuleMetadata {
        id: "model-flagship-for-classification",
        title: "Flagship Model Used for Classification",
        category: "Model Routing",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "Short classification, labeling, sentiment, or routing prompts sent to an expensive flagship model.",
        why_it_costs_money: "Frontier models can cost 10x to 30x more per token than fast small models (such as Haiku, GPT mini, or Gemini Flash) that achieve comparable accuracy on simple classification tasks.",
        how_to_fix: "Route classification calls to a smaller fast-tier model, cap output tokens tightly, and evaluate accuracy on a small labeled sample before rolling out.",
    },
    RuleMetadata {
        id: "model-flagship-for-extraction",
        title: "Flagship Model Used for Structured Extraction",
        category: "Model Routing",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "Structured data extraction or JSON parsing prompts routed to an expensive flagship model.",
        why_it_costs_money: "Routine field extraction rarely needs frontier reasoning. Paying flagship per-token rates on high-volume extraction pipelines multiplies costs by 5x to 20x.",
        how_to_fix: "Switch extraction workloads to a fast structured-output model with JSON schema enforcement and validate accuracy on representative documents.",
    },
    RuleMetadata {
        id: "model-reasoning-effort-default-high",
        title: "Reasoning Effort Set or Defaulted to High",
        category: "Model Routing",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "OpenAI reasoning or GPT-5/6 calls that explicitly set reasoning_effort=\"high\" (or omit it on models that default high).",
        why_it_costs_money: "Hidden reasoning tokens are billed at full output-token rates, which are 3x to 8x higher than input tokens. High reasoning effort can generate thousands of hidden tokens even for routine prompts.",
        how_to_fix: "Set reasoning_effort=\"medium\" (or \"low\" for simple tasks) unless benchmarks prove high effort is needed, or run `tt-inspect . --only model-reasoning-effort-default-high --fix`.",
    },
    RuleMetadata {
        id: "model-thinking-budget-excessive",
        title: "Excessive Extended Thinking Budget",
        category: "Model Routing",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "Anthropic thinking.budget_tokens or Gemini thinking_budget / thinkingBudget literals set to 16,000 tokens or higher.",
        why_it_costs_money: "Thinking tokens are billed as output tokens. A 16k+ token thinking budget lets every single request burn large amounts of expensive output spend before the visible answer even starts.",
        how_to_fix: "Lower budget_tokens / thinking_budget to a tighter ceiling (such as 4,096 to 8,192 tokens) for standard tasks, or run `tt-inspect . --only model-thinking-budget-excessive --fix`.",
    },
    RuleMetadata {
        id: "openai-web-search-high-context-size",
        title: "OpenAI Web Search Context Size Set to High",
        category: "Model Routing",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "OpenAI web_search / web_search_preview tool definitions or Chat Completions web_search_options setting literal search_context_size to \"high\".",
        why_it_costs_money: "High web-search context size injects substantially larger search excerpts into the prompt and incurs higher per-call web-search pricing than \"medium\" or \"low\".",
        how_to_fix: "Set search_context_size to \"medium\" (or \"low\" for simple lookups), or run `tt-inspect . --only openai-web-search-high-context-size --fix`.",
    },
    RuleMetadata {
        id: "raw-document-to-vision-model",
        title: "Raw Image or PDF Sent to Vision Model",
        category: "Model Routing",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "LLM calls sending raw image_url, input_image, or base64-encoded image/PDF payloads directly to a vision-capable model.",
        why_it_costs_money: "High-resolution images and multi-page PDFs expand into thousands of vision input tokens that are re-billed on every turn, costing far more than compact extracted text.",
        how_to_fix: "Extract text via OCR or a PDF parser up front (or downscale images and cache the extracted summary) so downstream turns consume compact text instead of raw pixels.",
    },
    // -----------------------------------------------------------------------
    // Output Limits (4 rules)
    // -----------------------------------------------------------------------
    RuleMetadata {
        id: "openai-reasoning-deprecated-max-tokens",
        title: "Deprecated max_tokens on OpenAI Reasoning Model",
        category: "Output Limits",
        severity: Severity::High,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "OpenAI chat.completions.create calls targeting o1, o3, o4-mini, gpt-5, or gpt-6 models that pass max_tokens instead of max_completion_tokens.",
        why_it_costs_money: "OpenAI has deprecated max_tokens, and its reasoning models reject requests that send it. max_completion_tokens replaces it and limits reasoning and visible output together.",
        how_to_fix: "Rename max_tokens to max_completion_tokens, or run `tt-inspect . --only openai-reasoning-deprecated-max-tokens --fix`.",
    },
    RuleMetadata {
        id: "output-no-max-tokens",
        title: "Missing Max Output Token Limit",
        category: "Output Limits",
        severity: Severity::High,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: Some("Opt-in autofix with --default-max-tokens <N>"),
        what_it_catches: "OpenAI, Anthropic, or Gemini generation calls that omit max_tokens, max_completion_tokens, or max_output_tokens.",
        why_it_costs_money: "Output tokens are typically 3x to 8x more expensive than input tokens. Without an explicit cap, a verbose or looping response can run all the way to the model's maximum output window.",
        how_to_fix: "Set an explicit output ceiling appropriate for the endpoint (max_tokens, max_completion_tokens, or max_output_tokens), or opt in to autofix with `tt-inspect . --only output-no-max-tokens --fix --default-max-tokens 4096`.",
    },
    RuleMetadata {
        id: "output-n-greater-than-one",
        title: "Multiple Completions Requested (n > 1)",
        category: "Output Limits",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "LLM calls requesting more than one completion per request via n > 1 or Gemini candidate_count / candidateCount > 1.",
        why_it_costs_money: "Every extra candidate is billed at full output token price, so n=3 immediately triples output spend on every request even if your app only uses the first result.",
        how_to_fix: "Set n=1 (or candidate_count=1) unless you genuinely consume every candidate, or run `tt-inspect . --only output-n-greater-than-one --fix`.",
    },
    RuleMetadata {
        id: "prompt-no-output-constraint",
        title: "Short-Answer Prompt Missing Output Cap",
        category: "Output Limits",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "Prompts asking for short outputs (yes/no, labels, classification, or brief extraction) without an API output limit or conciseness constraint.",
        why_it_costs_money: "Models frequently pad short answers with explanations and disclaimers. Across high-volume endpoints, those extra output tokens multiply output bills several times over.",
        how_to_fix: "Add a tight max_tokens / max_completion_tokens cap (for example 32 to 256 tokens) and instruct the model to return only the structured answer.",
    },
    // -----------------------------------------------------------------------
    // Repo Config (5 rules)
    // -----------------------------------------------------------------------
    RuleMetadata {
        id: "config-agents-md-contains-secrets",
        title: "Secrets Found in Agent Config File",
        category: "Repo Config",
        severity: Severity::Critical,
        languages: LANGS_MARKDOWN,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "Strings in the published key formats of Anthropic, OpenAI, AWS, Google, GitHub or Stripe inside AGENTS.md, CLAUDE.md, .cursorrules or .cursor/rules/*.md.",
        why_it_costs_money: "Anyone who can read the file can spend on the key, and AI tools send the file's contents to a model.",
        how_to_fix: "Revoke the key with the vendor, remove it from the file, and refer to an environment variable by name.",
    },
    RuleMetadata {
        id: "config-agents-md-too-long",
        title: "Agent Config File Exceeds 4,000 Tokens",
        category: "Repo Config",
        severity: Severity::High,
        languages: LANGS_ALL,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "AGENTS.md, CLAUDE.md, or .cursorrules files larger than 4,000 tokens.",
        why_it_costs_money: "Coding agents inject these repo instruction files into the system prompt of every single session and sub-agent turn, multiplying oversized docs across hundreds of daily LLM calls.",
        how_to_fix: "Keep AGENTS.md / CLAUDE.md concise (under 2,000 to 4,000 tokens) and link to deeper docs that agents can open only when needed.",
    },
    RuleMetadata {
        id: "config-no-agents-md",
        title: "LLM Repo Missing AGENTS.md / CLAUDE.md",
        category: "Repo Config",
        severity: Severity::Medium,
        languages: LANGS_ALL,
        autofixable: false,
        autofix_note: None,
        what_it_catches: "Repositories importing LLM SDKs that have no AGENTS.md, CLAUDE.md, or .cursorrules guidance file.",
        why_it_costs_money: "Without compact repository instructions, coding agents burn thousands of extra exploration tokens scanning files, guessing test commands, and repeating mistakes every session.",
        how_to_fix: "Add a short AGENTS.md or CLAUDE.md at the repository root documenting architecture, build/test commands, and cost/caching conventions.",
    },
    RuleMetadata {
        id: "openai-responses-store-default-true",
        title: "OpenAI Responses API Persists Payloads by Default",
        category: "Repo Config",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "OpenAI responses.create calls without previous_response_id that explicitly set store=true or omit store (which defaults to true).",
        why_it_costs_money: "Leaving store enabled on stateless calls silently persists prompt and response payloads server-side, creating data-retention governance risk and unnecessary stateful storage overhead.",
        how_to_fix: "Pass store=False (Python) or store: false (TypeScript/JavaScript) on stateless Responses API calls, or run `tt-inspect . --only openai-responses-store-default-true --fix`.",
    },
    RuleMetadata {
        id: "openai-stream-missing-include-usage",
        title: "OpenAI Stream Missing Usage Telemetry",
        category: "Repo Config",
        severity: Severity::Medium,
        languages: LANGS_CODE,
        autofixable: true,
        autofix_note: None,
        what_it_catches: "Streaming OpenAI chat.completions.create calls that do not set stream_options.include_usage. Files that use another endpoint are skipped, because not every compatible server accepts the option.",
        why_it_costs_money: "OpenAI leaves token counts out of streamed responses unless you ask for them, so these calls are missing from any cost or cache tracking built on the response.",
        how_to_fix: "Pass stream_options={\"include_usage\": True} (Python) or stream_options: { include_usage: true } (TypeScript/JavaScript), or run `tt-inspect . --only openai-stream-missing-include-usage --fix`.",
    },
];

/// Rules that run when nothing else is asked for.
///
/// A rule earns a place here only if each finding is a fact the reader can
/// check: the vendor rejects the request, or the vendor documents the charge.
/// `corpora/FP_REPORT.md` holds the measurements on real repositories. Every
/// other rule is experimental and runs by name (`--only`) or `--experimental`.
pub const DEFAULT_RULE_IDS: &[&str] = &[
    "cache-anthropic-ttl-order-invalid",
    "cache-anthropic-breakpoint-overflow",
    "cache-anthropic-below-min-tokens",
    "cache-anthropic-prompt-cache-missing",
    "cache-openai-volatile-prompt-cache-key",
    "config-agents-md-contains-secrets",
    "model-deprecated",
    "openai-reasoning-deprecated-max-tokens",
    "openai-stream-missing-include-usage",
    "prompt-dynamic-prefix-breaks-cache",
];

/// `true` when `id` runs by default.
#[must_use]
pub fn is_default_rule(id: &str) -> bool {
    DEFAULT_RULE_IDS.contains(&id)
}

/// Return metadata for all 45 shipped Tier-1 rules in deterministic order.
#[must_use]
pub fn rule_catalog() -> &'static [RuleMetadata] {
    RULE_CATALOG
}

/// Look up plain-English metadata for an exact Tier-1 rule ID.
#[must_use]
pub fn lookup_rule(id: &str) -> Option<&'static RuleMetadata> {
    let trimmed = id.trim();
    RULE_CATALOG.iter().find(|meta| meta.id == trimmed)
}

/// Pure-stdlib Levenshtein edit distance between two strings (by Unicode scalar value).
fn levenshtein(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let m = a_chars.len();
    let n = b_chars.len();
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }

    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];

    for (i, &ac) in a_chars.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b_chars.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    prev[n]
}

/// Suggest the closest valid Tier-1 rule ID for a mistyped or partial input.
///
/// Uses pure-stdlib Levenshtein distance (`<= 6`), falling back to substring
/// matching when `input` has at least 3 characters.
#[must_use]
pub fn suggest_similar_rule(input: &str) -> Option<&'static str> {
    let needle = input.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }

    let mut best: Option<(usize, &'static str)> = None;
    for meta in RULE_CATALOG {
        let dist = levenshtein(&needle, meta.id);
        match best {
            Some((best_dist, best_id))
                if dist > best_dist || (dist == best_dist && meta.id >= best_id) => {}
            _ => best = Some((dist, meta.id)),
        }
    }

    if let Some((dist, id)) = best {
        if dist <= 6 {
            return Some(id);
        }
    }

    if needle.len() >= 3 {
        let mut sub_best: Option<(usize, &'static str)> = None;
        for meta in RULE_CATALOG {
            if meta.id.contains(&needle) || needle.contains(meta.id) {
                let len_diff = meta.id.len().abs_diff(needle.len());
                match sub_best {
                    Some((best_diff, best_id))
                        if len_diff > best_diff
                            || (len_diff == best_diff && meta.id >= best_id) => {}
                    _ => sub_best = Some((len_diff, meta.id)),
                }
            }
        }
        if let Some((_, id)) = sub_best {
            return Some(id);
        }
    }

    None
}

/// Validated choice of rules used across CLI, autofix, and MCP.
///
/// `only` runs exactly the named rules, experimental or not. Otherwise the
/// default rules run, or every rule when `experimental` is set. `exclude` is
/// applied last.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuleFilter {
    pub only: Vec<String>,
    pub exclude: Vec<String>,
    pub experimental: bool,
}

fn parse_rule_list(raw: Vec<String>, flag_label: &str) -> Result<Vec<String>, String> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for entry in raw {
        for piece in entry.split(',') {
            let trimmed = piece.trim();
            if trimmed.is_empty() {
                continue;
            }
            if seen.insert(trimmed.to_string()) {
                out.push(trimmed.to_string());
            }
        }
    }
    if out.is_empty() {
        return Err(format!(
            "{flag_label} must specify at least one rule ID; run `tt-inspect --list-rules` to view all rules"
        ));
    }
    Ok(out)
}

impl RuleFilter {
    /// Parse, deduplicate, and validate `only` and `exclude` rule IDs against
    /// [`all_rules()`].
    ///
    /// Fails closed when:
    /// - Any provided rule ID is unknown (suggesting the closest valid ID when possible).
    /// - A non-empty `only`/`exclude` argument list contains only blank entries.
    /// - The combined `only` and `exclude` sets leave 0 active rules.
    pub fn new(only: Vec<String>, exclude: Vec<String>) -> Result<Self, String> {
        Self::with_options(only, exclude, false)
    }

    /// [`RuleFilter::new`], choosing whether experimental rules run too.
    pub fn with_options(
        only: Vec<String>,
        exclude: Vec<String>,
        experimental: bool,
    ) -> Result<Self, String> {
        let parsed_only = parse_rule_list(only, "--only")?;
        let parsed_exclude = parse_rule_list(exclude, "--exclude")?;

        let shipped_rules = all_rules();
        let valid_ids: HashSet<&str> = shipped_rules.iter().map(|r| r.id()).collect();

        for id in parsed_only.iter().chain(parsed_exclude.iter()) {
            if !valid_ids.contains(id.as_str()) {
                if let Some(suggestion) = suggest_similar_rule(id) {
                    return Err(format!(
                        "unknown rule ID '{id}'; did you mean '{suggestion}'? Run `tt-inspect --list-rules` to see all available rules."
                    ));
                }
                return Err(format!(
                    "unknown rule ID '{id}'. Run `tt-inspect --list-rules` to see all available rules."
                ));
            }
        }

        let filter = Self {
            only: parsed_only,
            exclude: parsed_exclude,
            experimental,
        };

        let active_count = valid_ids.iter().filter(|id| filter.matches(id)).count();
        if active_count == 0 {
            return Err(
                "rule filter leaves 0 active rules (every selected rule was also excluded); adjust --only / --exclude so at least one rule remains active."
                    .to_string(),
            );
        }

        Ok(filter)
    }

    /// Returns `true` when this filter selects exactly the default rules.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.only.is_empty() && self.exclude.is_empty() && !self.experimental
    }

    /// Returns `true` if `rule_id` passes this filter.
    #[must_use]
    pub fn matches(&self, rule_id: &str) -> bool {
        let selected = if self.only.is_empty() {
            self.experimental || is_default_rule(rule_id)
        } else {
            self.only.iter().any(|id| id == rule_id)
        };
        if !selected {
            return false;
        }
        if self.exclude.iter().any(|id| id == rule_id) {
            return false;
        }
        true
    }

    /// Filter a list of rule trait objects down to those matching this filter.
    #[must_use]
    pub fn filter_rules(&self, rules: Vec<Box<dyn Rule>>) -> Vec<Box<dyn Rule>> {
        rules
            .into_iter()
            .filter(|rule| self.matches(rule.id()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use tt_inspect_core::Language;

    use super::*;

    fn language_label(lang: Language) -> &'static str {
        match lang {
            Language::Python => "python",
            Language::Typescript => "typescript",
            Language::Javascript => "javascript",
            Language::Markdown => "markdown",
        }
    }

    #[test]
    fn catalog_matches_all_rules_one_to_one_including_severity_and_languages() {
        let catalog = rule_catalog();
        let rules = all_rules();

        assert_eq!(catalog.len(), 45, "expected exactly 45 catalog rules");
        assert_eq!(
            catalog.len(),
            rules.len(),
            "catalog rule count must equal all_rules() count"
        );

        let mut catalog_by_id: BTreeMap<&str, &RuleMetadata> = BTreeMap::new();
        for meta in catalog {
            assert!(
                catalog_by_id.insert(meta.id, meta).is_none(),
                "duplicate rule ID in catalog: {}",
                meta.id
            );
            assert!(
                RULE_CATEGORIES.contains(&meta.category),
                "unexpected category '{}' on rule {}",
                meta.category,
                meta.id
            );
            assert!(!meta.title.trim().is_empty(), "blank title on {}", meta.id);
            assert!(
                !meta.what_it_catches.trim().is_empty(),
                "blank what_it_catches on {}",
                meta.id
            );
            assert!(
                !meta.why_it_costs_money.trim().is_empty(),
                "blank why_it_costs_money on {}",
                meta.id
            );
            assert!(
                !meta.how_to_fix.trim().is_empty(),
                "blank how_to_fix on {}",
                meta.id
            );
            // Keep plain-English catalog prose completely free of em-dashes.
            for field in [
                meta.title,
                meta.what_it_catches,
                meta.why_it_costs_money,
                meta.how_to_fix,
            ] {
                assert!(
                    !field.contains('—'),
                    "catalog prose for {} must not contain em-dash: {field}",
                    meta.id
                );
            }
            if let Some(note) = meta.autofix_note {
                assert!(
                    !note.contains('—'),
                    "autofix_note for {} must not contain em-dash: {note}",
                    meta.id
                );
            }
        }

        let mut registered_ids = BTreeSet::new();
        for rule in &rules {
            let id = rule.id();
            assert!(
                registered_ids.insert(id),
                "duplicate rule in all_rules: {id}"
            );
            let meta = catalog_by_id
                .get(id)
                .unwrap_or_else(|| panic!("rule '{id}' missing from rule_catalog()"));
            assert_eq!(
                meta.severity,
                rule.severity(),
                "severity mismatch for rule '{id}'"
            );

            let expected_langs: Vec<&str> = rule
                .supported_languages()
                .iter()
                .copied()
                .map(language_label)
                .collect();
            assert_eq!(
                meta.languages,
                expected_langs.as_slice(),
                "supported languages mismatch for rule '{id}'"
            );
        }

        let catalog_ids: BTreeSet<&str> = catalog_by_id.keys().copied().collect();
        assert_eq!(catalog_ids, registered_ids);
    }

    #[test]
    fn catalog_autofixable_flag_matches_core_autofixable_rule_ids_one_to_one() {
        let mut autofix_count = 0usize;
        for meta in rule_catalog() {
            let expected = tt_inspect_core::output::is_rule_autofixable(meta.id);
            assert_eq!(
                meta.autofixable, expected,
                "autofixable parity mismatch for rule '{}'",
                meta.id
            );
            if meta.autofixable {
                autofix_count += 1;
            }
        }
        assert_eq!(
            autofix_count,
            tt_inspect_core::output::AUTOFIXABLE_RULE_IDS.len()
        );
        assert_eq!(autofix_count, 25);

        let no_max = lookup_rule("output-no-max-tokens").expect("output-no-max-tokens exists");
        assert!(!no_max.autofixable);
        assert_eq!(
            no_max.autofix_note,
            Some("Opt-in autofix with --default-max-tokens <N>")
        );
    }

    #[test]
    fn lookup_and_suggest_similar_rule_handle_exact_typos_and_substrings() {
        assert_eq!(
            lookup_rule("cache-anthropic-ttl-order-invalid").map(|r| r.title),
            Some("Anthropic Cache TTL Order Invalid")
        );
        assert!(lookup_rule("does-not-exist").is_none());

        assert_eq!(
            suggest_similar_rule("model-deprected"),
            Some("model-deprecated")
        );
        assert_eq!(
            suggest_similar_rule("output-no-max-token"),
            Some("output-no-max-tokens")
        );
        assert_eq!(
            suggest_similar_rule("cache-anthropic-ttl-order"),
            Some("cache-anthropic-ttl-order-invalid")
        );
        // Substring fallback when distance > 6.
        assert_eq!(
            suggest_similar_rule("max-tokens"),
            Some("output-no-max-tokens")
        );
        assert_eq!(suggest_similar_rule(""), None);
        assert_eq!(suggest_similar_rule("zzzzzzzzzzzzzzzz"), None);
    }

    #[test]
    fn rule_filter_splits_commas_dedups_validates_and_filters() {
        let empty = RuleFilter::new(vec![], vec![]).unwrap();
        assert!(empty.is_empty());
        assert_eq!(
            empty.filter_rules(all_rules()).len(),
            DEFAULT_RULE_IDS.len()
        );

        let every = RuleFilter::with_options(vec![], vec![], true).unwrap();
        assert!(!every.is_empty());
        assert_eq!(every.filter_rules(all_rules()).len(), 45);

        let only = RuleFilter::new(
            vec![
                " model-deprecated , output-n-greater-than-one ".into(),
                "model-deprecated".into(),
            ],
            vec![],
        )
        .unwrap();
        assert!(!only.is_empty());
        assert_eq!(
            only.only,
            vec!["model-deprecated", "output-n-greater-than-one"]
        );
        assert!(only.matches("model-deprecated"));
        assert!(only.matches("output-n-greater-than-one"));
        assert!(!only.matches("output-no-max-tokens"));
        let filtered = only.filter_rules(all_rules());
        assert_eq!(filtered.len(), 2);

        let exclude = RuleFilter::with_options(
            vec![],
            vec!["config-no-agents-md,output-no-max-tokens".into()],
            true,
        )
        .unwrap();
        assert!(!exclude.matches("config-no-agents-md"));
        assert!(!exclude.matches("output-no-max-tokens"));
        assert!(exclude.matches("model-deprecated"));
        assert_eq!(exclude.filter_rules(all_rules()).len(), 43);

        let combo = RuleFilter::new(
            vec!["model-deprecated,output-n-greater-than-one".into()],
            vec!["output-n-greater-than-one".into()],
        )
        .unwrap();
        assert_eq!(combo.filter_rules(all_rules()).len(), 1);
        assert!(combo.matches("model-deprecated"));
        assert!(!combo.matches("output-n-greater-than-one"));
    }

    #[test]
    fn default_rules_exist_and_experimental_rules_need_asking_for() {
        for id in DEFAULT_RULE_IDS {
            assert!(lookup_rule(id).is_some(), "unknown default rule {id}");
        }
        let default = RuleFilter::default();
        assert!(default.matches("model-deprecated"));
        assert!(!default.matches("output-no-max-tokens"));

        let named = RuleFilter::new(vec!["output-no-max-tokens".into()], vec![]).unwrap();
        assert!(named.matches("output-no-max-tokens"));

        let excluded = RuleFilter::new(vec![], vec!["model-deprecated".into()]).unwrap();
        assert!(!excluded.matches("model-deprecated"));
        assert!(!excluded.matches("output-no-max-tokens"));
    }

    #[test]
    fn rule_filter_rejects_unknown_ids_with_suggestion_and_empty_effective_set() {
        let err = RuleFilter::new(vec!["model-deprected".into()], vec![]).unwrap_err();
        assert!(
            err.contains("did you mean 'model-deprecated'?"),
            "expected suggestion in error: {err}"
        );

        let err_ex = RuleFilter::new(vec![], vec!["output-no-max-token".into()]).unwrap_err();
        assert!(
            err_ex.contains("did you mean 'output-no-max-tokens'?"),
            "expected suggestion in error: {err_ex}"
        );

        // `only` and `exclude` cancel out completely -> fail closed.
        let empty_set_err = RuleFilter::new(
            vec!["model-deprecated".into()],
            vec!["model-deprecated".into()],
        )
        .unwrap_err();
        assert!(
            empty_set_err.contains("0 active rules"),
            "expected empty active set error: {empty_set_err}"
        );

        // Excluding all 45 rules -> fail closed.
        let all_ids: Vec<String> = rule_catalog().iter().map(|r| r.id.to_string()).collect();
        let all_excluded_err = RuleFilter::with_options(vec![], all_ids.clone(), true).unwrap_err();
        assert!(RuleFilter::new(vec![], all_ids).is_err());
        assert!(
            all_excluded_err.contains("0 active rules"),
            "expected empty active set error: {all_excluded_err}"
        );

        // Non-empty input with only blank/comma tokens -> fail closed.
        assert!(RuleFilter::new(vec![" , ".into()], vec![]).is_err());
    }
}
