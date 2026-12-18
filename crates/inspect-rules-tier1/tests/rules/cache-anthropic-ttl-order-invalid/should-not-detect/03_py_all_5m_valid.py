import anthropic

client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=[{"name": "t1", "input_schema": {}, "cache_control": {"type": "ephemeral", "ttl": "5m"}}],
    system=[{"type": "text", "text": "Policy", "cache_control": {"type": "ephemeral"}}],
    messages=[{"role": "user", "content": "hi"}],
)
