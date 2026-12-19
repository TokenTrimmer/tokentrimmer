import { generateText, tool } from "ai";
import { anthropic } from "@ai-sdk/anthropic";

export async function run(prompt: string, opts: any) {
  return generateText({
    model: anthropic("claude-sonnet-4-6"),
    maxSteps: 5,
    tools: { ping: tool({ description: "Ping host" }) },
    providerOptions: opts,
    prompt,
  });
}
