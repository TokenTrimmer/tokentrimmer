import OpenAI from "openai";

const client = new OpenAI();

export async function run(mcpClient: any, prompt: string) {
  return client.responses.create({
    model: "gpt-5.4",
    store: false,
    max_tool_calls: 5,
    tools: (await mcpClient.listTools()).tools.slice(0, 5),
    input: prompt,
  });
}
