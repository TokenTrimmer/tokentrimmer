from langgraph.graph import StateGraph

graph = StateGraph(dict).compile()
res = graph.invoke({"messages": []}, config={"recursion_limit": 50})
