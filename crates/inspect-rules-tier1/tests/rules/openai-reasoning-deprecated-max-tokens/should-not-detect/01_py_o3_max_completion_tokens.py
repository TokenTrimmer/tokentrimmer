from openai import OpenAI

client = OpenAI()
resp = client.chat.completions.create(
    model="o3",
    max_completion_tokens=1024,
    messages=[{"role": "user", "content": "Solve it."}],
)
