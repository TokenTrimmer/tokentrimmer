import anthropic

client = anthropic.Anthropic()
ALLOWED = {"search_docs", "get_issue"}

async def run(session, prompt: str):
    resp = await session.list_tools()
    tools = [t for t in resp.tools if t.name in ALLOWED]
    return client.messages.create(
        model="claude-sonnet-4-6",
        max_tokens=1024,
        tools=tools,
        messages=[{"role": "user", "content": prompt}],
    )
