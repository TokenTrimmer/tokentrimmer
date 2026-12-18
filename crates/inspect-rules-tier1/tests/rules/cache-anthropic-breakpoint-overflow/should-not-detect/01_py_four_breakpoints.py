import anthropic

client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=[{"name": "search", "input_schema": {}, "cache_control": {"type": "ephemeral"}}],
    system=[{"type": "text", "text": "Static rules", "cache_control": {"type": "ephemeral"}}],
    messages=[
        {"role": "user", "content": [{"type": "text", "text": "Turn 1", "cache_control": {"type": "ephemeral"}}]},
        {"role": "user", "content": [{"type": "text", "text": "Turn 2", "cache_control": {"type": "ephemeral"}}]},
    ],
)
