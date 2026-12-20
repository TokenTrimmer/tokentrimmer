import OpenAI from "openai";

const client = new OpenAI();
export async function ask(tools: any[], max_tool_calls: number, input: string) {
  return client.responses.create({
    model: "gpt-5.4",
    store: false,
    tools,
    max_tool_calls,
    input,
  });
}
