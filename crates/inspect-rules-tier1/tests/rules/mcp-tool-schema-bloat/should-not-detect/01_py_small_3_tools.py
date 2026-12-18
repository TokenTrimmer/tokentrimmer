from openai import OpenAI

client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-5.4",
    tools=[
        {"name": "mcp_tool_0", "description": "Execute MCP tool 0 xxxxxxxxxxxx", "input_schema": {"type": "object"}},
        {"name": "mcp_tool_1", "description": "Execute MCP tool 1 xxxxxxxxxxxx", "input_schema": {"type": "object"}},
        {"name": "mcp_tool_2", "description": "Execute MCP tool 2 xxxxxxxxxxxx", "input_schema": {"type": "object"}}
    ],
    messages=[{"role": "user", "content": "hi"}],
)
