from openai import AsyncOpenAI

client = AsyncOpenAI()
async def ask():
    return await client.chat.completions.create(
        model="gpt-5.4",
        messages=[{"role": "user", "content": "Hello"}],
        stream=True,
        stream_options={},
    )
