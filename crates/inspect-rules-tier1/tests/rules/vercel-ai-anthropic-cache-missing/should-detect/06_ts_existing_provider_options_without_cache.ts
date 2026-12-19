import { generateText, tool } from "ai";
import { anthropic } from "@ai-sdk/anthropic";

export async function analyze(prompt: string) {
  return generateText({
    model: anthropic("claude-sonnet-4-6"),
    maxSteps: 5,
    tools: {
      querySql: tool({ description: "Run read-only SQL query" }),
    },
    providerOptions: {
      anthropic: { sendReasoning: false },
    },
    prompt,
  });
}
