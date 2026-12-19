from langchain.agents import AgentExecutor

def build(agent, **kwargs):
    return AgentExecutor(agent=agent, **kwargs)
