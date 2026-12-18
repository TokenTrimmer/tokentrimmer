import anthropic

client = anthropic.Anthropic()
with client.messages.stream(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=list(set(enabled_tools)),
    messages=[{"role": "user", "content": "Plan next step"}],
) as stream:
    pass
