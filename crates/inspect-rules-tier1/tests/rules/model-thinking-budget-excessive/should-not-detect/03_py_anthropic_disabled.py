import anthropic

client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    thinking={"type": "disabled", "budget_tokens": 32000},
    messages=[{"role": "user", "content": "hi"}],
)
