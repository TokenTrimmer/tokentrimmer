import uuid
from openai import OpenAI

client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    prompt_cache_key=f"agent-{uuid.uuid4()}",
    input="Classify this ticket.",
)
