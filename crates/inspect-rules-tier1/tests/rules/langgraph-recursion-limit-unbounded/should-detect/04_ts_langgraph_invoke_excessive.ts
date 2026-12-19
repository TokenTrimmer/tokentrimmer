import { StateGraph } from "@langchain/langgraph";

const app = new StateGraph(Annotation).compile();

export async function runGraph(input: Record<string, unknown>) {
  return app.invoke(input, {
    configurable: { thread_id: "t-1" },
    recursionLimit: 120,
  });
}
