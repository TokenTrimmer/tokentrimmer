import anthropic

client = anthropic.Anthropic()
client.messages.create(
    model=MODEL_ID,
    max_tokens=1024,
    system=[{"type": "text", "text": "Be brief and accurate.", "cache_control": {"type": "ephemeral"}}],
    messages=[{"role": "user", "content": q}],
)
