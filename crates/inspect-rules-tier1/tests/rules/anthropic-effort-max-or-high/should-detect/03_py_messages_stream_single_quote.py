import anthropic

client = anthropic.Anthropic()
with client.messages.stream(
    model="claude-sonnet-4-6",
    max_tokens=2048,
    system=[{"type": "text", "text": "Draft RFC.", "cache_control": {"type": "ephemeral"}}],
    output_config={'effort': 'high'},
    messages=[{"role": "user", "content": "Draft outline."}],
) as stream:
    pass
