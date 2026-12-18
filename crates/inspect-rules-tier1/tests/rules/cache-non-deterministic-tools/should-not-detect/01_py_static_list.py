import anthropic

client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=[tool_a, tool_b],
    messages=[{"role": "user", "content": "Hello"}],
)
