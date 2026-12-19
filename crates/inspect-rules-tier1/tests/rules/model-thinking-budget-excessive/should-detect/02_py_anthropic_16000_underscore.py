import anthropic

client = anthropic.Anthropic()
client.messages.stream(
    model="claude-opus-4-7",
    max_tokens=20000,
    thinking={"type": "enabled", "budget_tokens": 16_000},
    messages=[{"role": "user", "content": "Analyze."}],
)
