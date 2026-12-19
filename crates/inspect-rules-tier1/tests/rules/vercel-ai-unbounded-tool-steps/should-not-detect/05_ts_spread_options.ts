import { generateText } from "ai";
import { openai } from "@ai-sdk/openai";

export async function run(baseOpts: Record<string, any>, tools: Record<string, any>) {
  return generateText({
    ...baseOpts,
    model: openai("gpt-5.4"),
    tools,
    prompt: "Check status",
  });
}
