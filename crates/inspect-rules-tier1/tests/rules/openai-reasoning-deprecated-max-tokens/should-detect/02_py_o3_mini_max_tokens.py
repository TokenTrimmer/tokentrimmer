from openai import AsyncOpenAI

client = AsyncOpenAI()

async def analyze(prompt: str):
    return await client.chat.completions.create(
        model="o3-mini",
        max_tokens=2048,
        messages=[{"role": "user", "content": prompt}],
    )
