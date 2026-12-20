from claude_agent_sdk import ClaudeAgentOptions, query

opts = ClaudeAgentOptions(
    allowed_tools=["Read", "Edit", "Bash"],
    permission_mode="acceptEdits",
)
