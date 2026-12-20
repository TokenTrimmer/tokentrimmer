import anthropic

client = anthropic.Anthropic()
client.messages.create(
    model="claude-opus-4-7",
    max_tokens=4096,
    output_config={"effort": configured_effort},
    messages=[{"role": "user", "content": "hi"}],
)
