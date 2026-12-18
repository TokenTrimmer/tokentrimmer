import anthropic

client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=[{"name": "t1", "input_schema": {}, "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
    system=[{"type": "text", "text": "Policy", "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
    messages=[{"role": "user", "content": "hi"}],
)
