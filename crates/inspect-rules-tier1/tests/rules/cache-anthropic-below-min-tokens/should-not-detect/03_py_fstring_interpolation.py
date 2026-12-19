import anthropic

client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    system=[{"type": "text", "text": f"Policy:\n{policy_text}", "cache_control": {"type": "ephemeral"}}],
    messages=[{"role": "user", "content": q}],
)
