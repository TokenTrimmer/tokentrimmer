import anthropic

client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=32000,
    thinking={"type": "enabled", "budget_tokens": 24000},
    messages=[{"role": "user", "content": "Solve."}],
)
