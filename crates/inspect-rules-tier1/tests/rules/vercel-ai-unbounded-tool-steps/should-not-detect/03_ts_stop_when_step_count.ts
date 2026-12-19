import { streamText, stepCountIs } from "ai";
import { openai } from "@ai-sdk/openai";

export async function run(prompt: string, tools: Record<string, any>) {
  return streamText({
    model: openai("gpt-5.4"),
    tools,
    stopWhen: stepCountIs(8),
    prompt,
  });
}
