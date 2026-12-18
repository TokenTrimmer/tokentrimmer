import anthropic

client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    system=[
        {
            "type": "text",
            "text": "System rubric.",
            "cache_control": {"type": "ephemeral", "ttl": "1h"},
        }
    ],
    tools=[
        {
            "name": "lookup_user",
            "input_schema": {"type": "object"},
            "cache_control": {"type": "ephemeral"},
        }
    ],
    messages=[{"role": "user", "content": "Check user 42."}],
)
