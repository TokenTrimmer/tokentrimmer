import { StateGraph } from "@langchain/langgraph";

const app = new StateGraph(Annotation).compile();
export async function run(input: any) {
  return app.stream(input, { recursionLimit: 25 });
}
