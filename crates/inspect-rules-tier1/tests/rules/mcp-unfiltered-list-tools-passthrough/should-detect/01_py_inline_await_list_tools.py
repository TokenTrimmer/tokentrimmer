import anthropic

client = anthropic.Anthropic()

async def run(session, prompt: str):
    return client.messages.create(
        model="claude-sonnet-4-6",
        max_tokens=1024,
        tools=(await session.list_tools()).tools,
        messages=[{"role": "user", "content": prompt}],
    )
