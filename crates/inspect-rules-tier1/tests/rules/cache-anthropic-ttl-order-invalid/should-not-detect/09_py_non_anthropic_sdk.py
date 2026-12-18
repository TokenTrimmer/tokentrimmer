from openai import OpenAI

client = OpenAI()
client.messages.create(
    tools=[{"cache_control": {"type": "ephemeral", "ttl": "5m"}}],
    system=[{"cache_control": {"type": "ephemeral", "ttl": "1h"}}],
)
