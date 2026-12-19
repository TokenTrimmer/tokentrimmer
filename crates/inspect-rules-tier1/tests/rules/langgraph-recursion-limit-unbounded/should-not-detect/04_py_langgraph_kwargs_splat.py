from langgraph.graph import StateGraph

graph = StateGraph(dict).compile()

def run(state: dict, extra: dict):
    return graph.invoke(state, config={**extra, "recursion_limit": 100})
