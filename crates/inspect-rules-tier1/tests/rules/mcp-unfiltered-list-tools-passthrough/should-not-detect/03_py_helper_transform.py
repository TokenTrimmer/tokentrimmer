from openai import OpenAI

client = OpenAI()

async def run(session, prompt: str):
    resp = await session.list_tools()
    return client.chat.completions.create(
        model="gpt-5.4",
        tools=select_tools_for_step(resp.tools, prompt),
        messages=[{"role": "user", "content": prompt}],
    )
