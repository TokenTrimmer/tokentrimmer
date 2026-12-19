from langgraph.graph import StateGraph

graph = StateGraph(dict).compile()

def run(state: dict, limit: int):
    return graph.invoke(state, config={"recursion_limit": limit})
