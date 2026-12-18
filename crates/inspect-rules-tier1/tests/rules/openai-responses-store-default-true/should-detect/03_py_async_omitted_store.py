from openai import AsyncOpenAI

client = AsyncOpenAI()


async def run(prompt: str):
    return await client.responses.create(
        model="gpt-5.4-mini",
        instructions="Return valid JSON only.",
        input=prompt,
    )
