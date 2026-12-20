from openai import AsyncOpenAI

client = AsyncOpenAI()

async def run_agent(prompt: str, my_tools):
    return await client.responses.create(
        model="gpt-5.4",
        store=False,
        prompt_cache_key="run-agent-v1",
        tools=my_tools,
        max_tool_calls=40,
        input=prompt,
    )
