from anthropic import AsyncAnthropic

client = AsyncAnthropic()

async def solve(prompt: str):
    return await client.beta.messages.create(
        model="claude-opus-4-7",
        max_tokens=8192,
        system=[{"type": "text", "text": "Solve math.", "cache_control": {"type": "ephemeral"}}],
        output_config={"effort": "max"},
        messages=[{"role": "user", "content": prompt}],
    )
