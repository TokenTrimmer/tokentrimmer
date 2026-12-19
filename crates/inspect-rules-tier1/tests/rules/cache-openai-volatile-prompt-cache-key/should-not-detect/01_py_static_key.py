from openai import OpenAI

client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    prompt_cache_key="support-triage-v1",
    input="hi",
)
