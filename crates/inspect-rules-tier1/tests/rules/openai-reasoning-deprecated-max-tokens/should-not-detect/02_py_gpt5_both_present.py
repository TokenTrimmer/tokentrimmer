from openai import OpenAI

client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-5.4",
    max_completion_tokens=1024,
    max_tokens=512,
    messages=[{"role": "user", "content": "Compat wrapper."}],
)
