from langgraph.graph import StateGraph

graph = StateGraph(dict).compile()

def run_research(query: str):
    return graph.invoke(
        {"messages": [("user", query)]},
        config={"recursion_limit": 200},
    )
