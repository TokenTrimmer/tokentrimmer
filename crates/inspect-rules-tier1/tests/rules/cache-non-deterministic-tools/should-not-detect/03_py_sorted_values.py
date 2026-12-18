import anthropic

client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=sorted(tool_registry.values(), key=lambda t: t["name"]),
    messages=[{"role": "user", "content": "Hello"}],
)
