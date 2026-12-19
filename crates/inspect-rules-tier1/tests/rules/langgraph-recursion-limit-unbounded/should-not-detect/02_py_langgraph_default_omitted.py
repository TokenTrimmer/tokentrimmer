from langgraph.graph import StateGraph

graph = StateGraph(dict).compile()
res = graph.invoke({"messages": [("user", "hi")]})
