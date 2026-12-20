from openai import OpenAI

client = OpenAI()

async def run(read, write, prompt: str):
    async with ClientSession(read, write) as session:
        mcp_tools = (await session.list_tools()).tools
        return client.responses.create(
            model="gpt-5.4",
            store=False,
            max_tool_calls=5,
            tools=mcp_tools,
            input=prompt,
        )
