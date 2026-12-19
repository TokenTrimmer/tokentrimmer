from langchain.agents import AgentExecutor

def build_executor(agent, tools):
    return AgentExecutor(
        agent=agent,
        tools=tools,
        verbose=True,
    )
