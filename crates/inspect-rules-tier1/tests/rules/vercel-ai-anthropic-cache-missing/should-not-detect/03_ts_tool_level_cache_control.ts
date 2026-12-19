import { generateText, tool } from "ai";
import { anthropic } from "@ai-sdk/anthropic";

export async function lookup(query: string) {
  return generateText({
    model: anthropic("claude-sonnet-4-6"),
    maxSteps: 5,
    tools: {
      searchKb: tool({
        description: "Search knowledge base",
        providerOptions: {
          anthropic: { cacheControl: { type: "ephemeral" } },
        },
      }),
    },
    prompt: query,
  });
}
