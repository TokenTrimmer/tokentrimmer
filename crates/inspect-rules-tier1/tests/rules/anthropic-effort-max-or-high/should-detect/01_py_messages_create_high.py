import anthropic

client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-opus-4-7",
    max_tokens=4096,
    system=[{"type": "text", "text": "Review code.", "cache_control": {"type": "ephemeral"}}],
    output_config={"effort": "high"},
    messages=[{"role": "user", "content": "Audit this function."}],
)
