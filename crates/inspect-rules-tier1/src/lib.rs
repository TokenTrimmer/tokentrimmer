//! The Tier-1 deterministic rules that ship at launch. See
//! `docs/01-inspect-rule-catalog.md`.

pub mod catalog;
pub mod model_migration;
pub mod model_retirements;
pub mod rules;

pub use catalog::{
    is_default_rule, lookup_rule, rule_catalog, suggest_similar_rule, RuleFilter, RuleMetadata,
    DEFAULT_RULE_IDS, RULE_CATEGORIES, RULE_DOCS_BASE_URL,
};
pub use model_retirements::{
    model_retirement, model_retirements, ModelRetirement, RETIREMENTS_AS_OF,
};

pub use rules::model_deprecated::{is_model_positional_callee, is_model_selecting_callee};
pub use rules::resolve::is_fixed_text;
pub use rules::AgentNoTerminationConditionRule;
pub use rules::AgentRunawayLoopTripwireRule;
pub use rules::AgentSdkUnboundedTurnsOrBudgetRule;
pub use rules::AnthropicEffortMaxOrHighRule;
pub use rules::CacheAnthropicBelowMinTokensRule;
pub use rules::CacheAnthropicBreakpointOverflowRule;
pub use rules::CacheAnthropicPromptCacheMissingRule;
pub use rules::CacheAnthropicToolsNotCachedRule;
pub use rules::CacheAnthropicTtlOrderInvalidRule;
pub use rules::CacheGeminiContextCacheMissingRule;
pub use rules::CacheNonDeterministicToolsRule;
pub use rules::CacheOpenaiPromptCacheEligibleRule;
pub use rules::CacheOpenaiPromptCacheKeyMissingRule;
pub use rules::CacheOpenaiPromptCacheRetentionEligibleRule;
pub use rules::CacheOpenaiVolatilePromptCacheKeyRule;
pub use rules::ConfigAgentsMdContainsSecretsRule;
pub use rules::ConfigAgentsMdTooLongRule;
pub use rules::ConfigNoAgentsMdRule;
pub use rules::ConversationUnboundedHistoryRule;
pub use rules::GeminiCachedContentExcessiveTtlRule;
pub use rules::InlineDataOffloadCandidateRule;
pub use rules::LanggraphRecursionLimitUnboundedRule;
pub use rules::LibAnthropicSdkNoCacheControlRule;
pub use rules::McpToolSchemaBloatRule;
pub use rules::McpUnfilteredListToolsPassthroughRule;
pub use rules::ModelDeprecatedRule;
pub use rules::ModelFlagshipForClassificationRule;
pub use rules::ModelFlagshipForExtractionRule;
pub use rules::ModelReasoningEffortDefaultHighRule;
pub use rules::ModelThinkingBudgetExcessiveRule;
pub use rules::OpenaiReasoningDeprecatedMaxTokensRule;
pub use rules::OpenaiResponsesStoreDefaultTrueRule;
pub use rules::OpenaiResponsesUnboundedToolCallsRule;
pub use rules::OpenaiStreamMissingIncludeUsageRule;
pub use rules::OpenaiWebSearchHighContextSizeRule;
pub use rules::OutputNGreaterThanOneRule;
pub use rules::OutputNoMaxTokensRule;
pub use rules::PromptBloatedSystemRule;
pub use rules::PromptDynamicPrefixBreaksCacheRule;
pub use rules::PromptNoOutputConstraintRule;
pub use rules::PromptVerboseFewShotRule;
pub use rules::PromptVolatileInSystemPromptRule;
#[cfg(feature = "vision-preview")]
pub use rules::RawDocumentToVisionModelRule;
pub use rules::VercelAiAnthropicCacheMissingRule;
pub use rules::VercelAiUnboundedToolStepsRule;

use tt_inspect_core::{Finding, Language, Rule, Severity};

/// Return the rules that run by default; see [`DEFAULT_RULE_IDS`].
pub fn default_rules() -> Vec<Box<dyn Rule>> {
    RuleFilter::default().filter_rules(all_rules())
}

/// Return every production Tier-1 rule, including experimental ones.
///
/// [`TestRule`] is **not** included — it is test-only.
pub fn all_rules() -> Vec<Box<dyn Rule>> {
    let rules: Vec<Box<dyn Rule>> = vec![
        Box::new(CacheAnthropicPromptCacheMissingRule::new()),
        Box::new(CacheOpenaiPromptCacheEligibleRule::new()),
        Box::new(LibAnthropicSdkNoCacheControlRule::new()),
        Box::new(ModelFlagshipForClassificationRule::new()),
        Box::new(ModelFlagshipForExtractionRule::new()),
        Box::new(ModelDeprecatedRule::new()),
        Box::new(OutputNoMaxTokensRule::new()),
        Box::new(PromptNoOutputConstraintRule::new()),
        Box::new(PromptBloatedSystemRule::new()),
        Box::new(PromptVerboseFewShotRule::new()),
        Box::new(ConversationUnboundedHistoryRule::new()),
        Box::new(AgentNoTerminationConditionRule::new()),
        Box::new(AgentRunawayLoopTripwireRule::new()),
        Box::new(ConfigNoAgentsMdRule::new()),
        Box::new(ConfigAgentsMdContainsSecretsRule::new()),
        Box::new(ConfigAgentsMdTooLongRule::new()),
        // Cost/cache rules added in inspect-new-rules.
        Box::new(CacheAnthropicToolsNotCachedRule::new()),
        Box::new(OutputNGreaterThanOneRule::new()),
        Box::new(ModelReasoningEffortDefaultHighRule::new()),
        Box::new(PromptDynamicPrefixBreaksCacheRule::new()),
        // Cache-maximizer: volatile token embedded anywhere in a system prompt.
        Box::new(PromptVolatileInSystemPromptRule::new()),
        // Code-offload: large CSV/log/JSON dump pasted inline into a prompt.
        Box::new(InlineDataOffloadCandidateRule::new()),
        // Phase-3 prompt-cache hygiene rules.
        Box::new(CacheAnthropicBreakpointOverflowRule::new()),
        Box::new(CacheNonDeterministicToolsRule::new()),
        // Phase-5 OpenAI prompt-cache shard locality rule.
        Box::new(CacheOpenaiPromptCacheKeyMissingRule::new()),
        // Wave-3C rules (#27-#30): Anthropic TTL monotonicity, OpenAI Responses
        // store default, Gemini context caching, and MCP tool schema bloat.
        Box::new(CacheAnthropicTtlOrderInvalidRule::new()),
        Box::new(OpenaiResponsesStoreDefaultTrueRule::new()),
        Box::new(CacheGeminiContextCacheMissingRule::new()),
        Box::new(McpToolSchemaBloatRule::new()),
        // Wave-8A-2 2026 Tier-1 rules (#31-#35): streaming usage telemetry,
        // excessive thinking budgets, volatile prompt cache keys, Anthropic
        // minimum cacheable token floor, and OpenAI 24h cache retention.
        Box::new(OpenaiStreamMissingIncludeUsageRule::new()),
        Box::new(ModelThinkingBudgetExcessiveRule::new()),
        Box::new(CacheOpenaiVolatilePromptCacheKeyRule::new()),
        Box::new(CacheAnthropicBelowMinTokensRule::new()),
        Box::new(CacheOpenaiPromptCacheRetentionEligibleRule::new()),
        // Wave-10A-2 2026 framework/SDK Tier-1 rules (#36-#40): OpenAI
        // reasoning deprecated max_tokens, Vercel AI unbounded tool steps &
        // Anthropic cache missing, LangGraph/AgentExecutor recursion bounds,
        // and Gemini CachedContent excessive/omitted TTL.
        Box::new(OpenaiReasoningDeprecatedMaxTokensRule::new()),
        Box::new(VercelAiUnboundedToolStepsRule::new()),
        Box::new(VercelAiAnthropicCacheMissingRule::new()),
        Box::new(LanggraphRecursionLimitUnboundedRule::new()),
        Box::new(GeminiCachedContentExcessiveTtlRule::new()),
        // Wave-16A-1 2026 Tier-1 rules (#41-#45): OpenAI Responses unbounded
        // tool calls, OpenAI web search high context size, Anthropic effort
        // max/high, agent SDK unbounded turns/budget, and MCP unfiltered
        // list_tools passthrough.
        Box::new(OpenaiResponsesUnboundedToolCallsRule::new()),
        Box::new(OpenaiWebSearchHighContextSizeRule::new()),
        Box::new(AnthropicEffortMaxOrHighRule::new()),
        Box::new(AgentSdkUnboundedTurnsOrBudgetRule::new()),
        Box::new(McpUnfilteredListToolsPassthroughRule::new()),
    ];
    // Document Lane (D1): raw image / base64-PDF fed straight to a vision model.
    #[cfg(feature = "vision-preview")]
    let rules = {
        let mut rules = rules;
        rules.push(Box::new(RawDocumentToVisionModelRule::new()));
        rules
    };
    rules
}

// ---------------------------------------------------------------------------
// TestRule — exists only to prove the engine end-to-end in tests.
// ---------------------------------------------------------------------------

/// Trivial rule that fires whenever source contains the literal token
/// `// TT_TEST_FIRE`.
///
/// This rule is **not** registered in [`all_rules()`] — it is test-only.
pub struct TestRule;

impl Rule for TestRule {
    fn id(&self) -> &'static str {
        "test-fire"
    }

    fn severity(&self) -> Severity {
        Severity::Low
    }

    fn supported_languages(&self) -> &'static [Language] {
        &[Language::Python, Language::Typescript, Language::Javascript]
    }

    fn check(&self, source: &str, language: Language, path: &str) -> Vec<Finding> {
        source
            .lines()
            .enumerate()
            .filter(|(_, l)| l.contains("// TT_TEST_FIRE"))
            .map(|(idx, l)| Finding {
                rule_id: "test-fire".into(),
                severity: Severity::Low,
                file: path.to_string(),
                line: (idx + 1) as u32,
                message: format!(
                    "TT_TEST_FIRE marker found in {language:?} file: {}",
                    l.trim()
                ),
                confidence: 1.0,
                fix_hint: Some("Remove the // TT_TEST_FIRE marker.".into()),
            })
            .collect()
    }
}
