import { generateText } from "ai";
import { anthropic } from "@ai-sdk/anthropic";

export async function run(prompt: string, sharedTools: Record<string, any>) {
  return generateText({
    model: anthropic("claude-sonnet-4-6"),
    maxSteps: 5,
    tools: sharedTools,
    prompt,
  });
}
