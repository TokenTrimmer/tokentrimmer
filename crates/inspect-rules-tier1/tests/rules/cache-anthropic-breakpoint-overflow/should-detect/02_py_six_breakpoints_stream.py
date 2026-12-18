from anthropic import Anthropic

client = Anthropic()
with client.messages.stream(
    model="claude-opus-4-8",
    max_tokens=2048,
    tools=[
        {"name": "t1", "input_schema": {}, "cache_control": {"type": "ephemeral"}},
        {"name": "t2", "input_schema": {}, "cache_control": {"type": "ephemeral"}},
    ],
    system=[
        {"type": "text", "text": "Base rules", "cache_control": {"type": "ephemeral"}},
        {"type": "text", "text": "Domain rules", "cache_control": {"type": "ephemeral"}},
    ],
    messages=[
        {"role": "user", "content": [{"type": "text", "text": "u1", "cache_control": {"type": "ephemeral"}}]},
        {"role": "user", "content": [{"type": "text", "text": "u2", "cache_control": {"type": "ephemeral"}}]},
    ],
) as stream:
    pass
