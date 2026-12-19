from openai import OpenAI

client = OpenAI()
resp = client.chat.completions.create(
    model="o3-mini",
    messages=[{"role": "user", "content": "Prove it."}],
)
