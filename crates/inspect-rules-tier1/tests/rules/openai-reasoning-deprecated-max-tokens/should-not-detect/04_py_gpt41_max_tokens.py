from openai import OpenAI

client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-4.1-mini",
    max_tokens=512,
    messages=[{"role": "user", "content": "Hello."}],
)
