from langgraph.prebuilt import create_react_agent

agent = create_react_agent(model, tools)

async def stream_task(state: dict):
    async for chunk in agent.astream(state, {"recursion_limit": 100}):
        yield chunk
