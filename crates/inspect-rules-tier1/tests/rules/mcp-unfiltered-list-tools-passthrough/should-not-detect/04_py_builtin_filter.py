import anthropic

client = anthropic.Anthropic()

async def run(session, prompt: str):
    resp = await session.list_tools()
    safe_tools = list(filter(is_allowed_tool, resp.tools))
    return client.messages.create(
        model="claude-sonnet-4-6",
        max_tokens=1024,
        tools=safe_tools,
        messages=[{"role": "user", "content": prompt}],
    )
