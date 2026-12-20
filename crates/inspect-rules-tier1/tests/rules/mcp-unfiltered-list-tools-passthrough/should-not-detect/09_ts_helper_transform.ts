import { streamText } from "ai";
import { openai } from "@ai-sdk/openai";

export async function run(mcpClient: any, prompt: string) {
  const { tools } = await mcpClient.listTools();
  return streamText({
    model: openai("gpt-5.4"),
    tools: convertAndFilterMcpTools(tools, prompt),
    maxSteps: 5,
    prompt,
  });
}
