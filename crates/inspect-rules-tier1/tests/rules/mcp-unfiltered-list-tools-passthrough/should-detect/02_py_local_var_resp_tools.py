from openai import OpenAI

client = OpenAI()

async def run(session, prompt: str):
    resp = await session.list_tools()
    return client.chat.completions.create(
        model="gpt-5.4",
        max_completion_tokens=1024,
        tools=resp.tools,
        messages=[{"role": "user", "content": prompt}],
    )
