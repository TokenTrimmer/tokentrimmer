import { generateText } from "ai";
import { anthropic } from "@ai-sdk/anthropic";

export async function reply(prompt: string) {
  return generateText({
    model: anthropic("claude-sonnet-4-6"),
    system: "Answer concisely in 2 sentences.",
    prompt,
  });
}
