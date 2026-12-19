import { streamText } from "ai";
import { anthropic } from "@ai-sdk/anthropic";

export async function run(prompt: string, tools: Record<string, any>) {
  return streamText({
    model: anthropic("claude-sonnet-4-6"),
    tools,
    maxSteps: 26,
    prompt,
  });
}
