import { generateText } from "ai";
import { openai } from "@ai-sdk/openai";

export async function run(mcpClient: any, prompt: string) {
  return generateText({
    model: openai("gpt-5.4"),
    tools: (await mcpClient.listTools()).tools,
    maxSteps: 5,
    prompt,
  });
}
