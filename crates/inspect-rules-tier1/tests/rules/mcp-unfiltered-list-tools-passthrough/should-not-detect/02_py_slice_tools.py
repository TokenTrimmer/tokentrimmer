from openai import OpenAI

client = OpenAI()

async def run(session, prompt: str):
    resp = await session.list_tools()
    return client.responses.create(
        model="gpt-5.4",
        store=False,
        max_tool_calls=5,
        tools=resp.tools[:5],
        input=prompt,
    )
