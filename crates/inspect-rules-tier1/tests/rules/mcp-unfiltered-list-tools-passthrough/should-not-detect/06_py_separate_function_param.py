import anthropic

client = anthropic.Anthropic()

async def count_mcp_tools(session):
    tools = (await session.list_tools()).tools
    return len(tools)

def call_claude(tools, prompt: str):
    return client.messages.create(
        model="claude-sonnet-4-6",
        max_tokens=1024,
        tools=tools,
        messages=[{"role": "user", "content": prompt}],
    )
