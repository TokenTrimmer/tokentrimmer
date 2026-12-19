import anthropic

client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=MY_TOOL_SCHEMAS,
    system=[{"type": "text", "text": "Short addendum.", "cache_control": {"type": "ephemeral"}}],
    messages=[{"role": "user", "content": q}],
)
