from openai import OpenAI

client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    prompt_cache_key="uuid-validator-v1",
    input="hi",
)
