from claude_agent_sdk import ClaudeAgentOptions

opts = ClaudeAgentOptions(
    allowed_tools=["Read", "Edit"],
    max_turns=25,
)
