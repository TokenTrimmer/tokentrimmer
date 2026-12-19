import { generateText, tool } from "ai";
import { anthropic } from "@ai-sdk/anthropic";

export async function run(baseOpts: Record<string, any>, prompt: string) {
  return generateText({
    ...baseOpts,
    model: anthropic("claude-sonnet-4-6"),
    tools: { ping: tool({ description: "Ping host" }) },
    prompt,
  });
}
