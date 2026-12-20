import anthropic

client = anthropic.Anthropic()

async def run(session, prompt: str):
    tools = (await session.list_tools()).tools
    tools = [t for t in tools if t.name.startswith("read_")]
    return client.messages.create(
        model="claude-sonnet-4-6",
        max_tokens=1024,
        tools=tools,
        messages=[{"role": "user", "content": prompt}],
    )
