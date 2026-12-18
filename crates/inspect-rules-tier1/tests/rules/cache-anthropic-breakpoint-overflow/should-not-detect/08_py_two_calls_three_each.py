import anthropic

client = anthropic.Anthropic()

r1 = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=512,
    system=[
        {"type": "text", "text": "a", "cache_control": {"type": "ephemeral"}},
        {"type": "text", "text": "b", "cache_control": {"type": "ephemeral"}},
    ],
    messages=[{"role": "user", "content": [{"type": "text", "text": "c", "cache_control": {"type": "ephemeral"}}]}],
)

r2 = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=512,
    system=[
        {"type": "text", "text": "d", "cache_control": {"type": "ephemeral"}},
        {"type": "text", "text": "e", "cache_control": {"type": "ephemeral"}},
    ],
    messages=[{"role": "user", "content": [{"type": "text", "text": "f", "cache_control": {"type": "ephemeral"}}]}],
)
