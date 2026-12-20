import anthropic

client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    output_config={"effort": "low"},
    messages=[{"role": "user", "content": "hi"}],
)
