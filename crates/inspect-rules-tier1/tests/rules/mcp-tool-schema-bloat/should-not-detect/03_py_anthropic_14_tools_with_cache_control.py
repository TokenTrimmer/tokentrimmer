import anthropic

client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=[
        {"name": "mcp_tool_0", "description": "Execute MCP tool 0 xxxxxxxxxxxx", "input_schema": {"type": "object"}},
        {"name": "mcp_tool_1", "description": "Execute MCP tool 1 xxxxxxxxxxxx", "input_schema": {"type": "object"}},
        {"name": "mcp_tool_2", "description": "Execute MCP tool 2 xxxxxxxxxxxx", "input_schema": {"type": "object"}},
        {"name": "mcp_tool_3", "description": "Execute MCP tool 3 xxxxxxxxxxxx", "input_schema": {"type": "object"}},
        {"name": "mcp_tool_4", "description": "Execute MCP tool 4 xxxxxxxxxxxx", "input_schema": {"type": "object"}},
        {"name": "mcp_tool_5", "description": "Execute MCP tool 5 xxxxxxxxxxxx", "input_schema": {"type": "object"}},
        {"name": "mcp_tool_6", "description": "Execute MCP tool 6 xxxxxxxxxxxx", "input_schema": {"type": "object"}},
        {"name": "mcp_tool_7", "description": "Execute MCP tool 7 xxxxxxxxxxxx", "input_schema": {"type": "object"}},
        {"name": "mcp_tool_8", "description": "Execute MCP tool 8 xxxxxxxxxxxx", "input_schema": {"type": "object"}},
        {"name": "mcp_tool_9", "description": "Execute MCP tool 9 xxxxxxxxxxxx", "input_schema": {"type": "object"}},
        {"name": "mcp_tool_10", "description": "Execute MCP tool 10 xxxxxxxxxxxx", "input_schema": {"type": "object"}},
        {"name": "mcp_tool_11", "description": "Execute MCP tool 11 xxxxxxxxxxxx", "input_schema": {"type": "object"}},
        {"name": "mcp_tool_12", "description": "Execute MCP tool 12 xxxxxxxxxxxx", "input_schema": {"type": "object"}},
        {"name": "mcp_last", "description": "Last tool", "input_schema": {"type": "object"}, "cache_control": {"type": "ephemeral"}}
    ],
    messages=[{"role": "user", "content": "hi"}],
)
