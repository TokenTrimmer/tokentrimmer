from claude_agent_sdk import ClaudeAgentOptions

opts = ClaudeAgentOptions(
    allowed_tools=["Read", "Bash"],
    max_budget_usd=2.5,
)
