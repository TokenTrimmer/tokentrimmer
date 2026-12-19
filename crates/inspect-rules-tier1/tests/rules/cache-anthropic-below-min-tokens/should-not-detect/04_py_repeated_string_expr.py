import anthropic

client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    system=[{"type": "text", "text": "context " * 500, "cache_control": {"type": "ephemeral"}}],
    messages=[{"role": "user", "content": q}],
)
