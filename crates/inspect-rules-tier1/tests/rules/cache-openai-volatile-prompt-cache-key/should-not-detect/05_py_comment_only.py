from openai import OpenAI

client = OpenAI()
# Bad example: prompt_cache_key=f"agent-{uuid.uuid4()}"
client.responses.create(
    model="gpt-5.4",
    prompt_cache_key="agent-v1",
    input="hi",
)
