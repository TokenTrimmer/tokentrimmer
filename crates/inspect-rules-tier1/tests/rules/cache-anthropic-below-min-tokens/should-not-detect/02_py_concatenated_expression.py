import anthropic

client = anthropic.Anthropic()
client.messages.create(
    model="claude-opus-4-7",
    max_tokens=1024,
    system=[{"type": "text", "text": "Header\n" + DOCS_BODY, "cache_control": {"type": "ephemeral"}}],
    messages=[{"role": "user", "content": q}],
)
