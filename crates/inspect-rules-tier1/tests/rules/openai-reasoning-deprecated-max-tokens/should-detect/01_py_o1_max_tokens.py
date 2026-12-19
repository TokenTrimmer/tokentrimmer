from openai import OpenAI

client = OpenAI()

def solve(prompt: str):
    return client.chat.completions.create(
        model="o1",
        max_tokens=1024,
        messages=[{"role": "user", "content": prompt}],
    )
