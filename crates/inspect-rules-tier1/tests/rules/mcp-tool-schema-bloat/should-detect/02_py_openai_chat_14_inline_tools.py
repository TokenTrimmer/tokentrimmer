from openai import OpenAI

client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-5.4",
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
        {"name": "mcp_tool_13", "description": "Execute MCP tool 13 xxxxxxxxxxxx", "input_schema": {"type": "object"}}
    ],
    messages=[{"role": "user", "content": "Investigate alert"}],
)
