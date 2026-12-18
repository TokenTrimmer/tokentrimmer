from anthropic import Anthropic

client = Anthropic()
resp = client.beta.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    system=[
        {
            "type": "text",
            "text": "Static policy instructions.",
            "cache_control": {"type": "ephemeral"},
        }
    ],
    messages=[
        {
            "role": "user",
            "content": [
                {
                    "type": "text",
                    "text": "Attached corpus context.",
                    "cache_control": {"type": "ephemeral", "ttl": "1h"},
                }
            ],
        }
    ],
)
