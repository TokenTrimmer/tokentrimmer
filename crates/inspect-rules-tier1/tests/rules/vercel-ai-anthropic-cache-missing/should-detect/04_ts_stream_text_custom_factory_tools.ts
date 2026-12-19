import { streamText, tool } from "ai";
import { createAnthropic } from "@ai-sdk/anthropic";

const customAnthropic = createAnthropic({ apiKey: process.env.ANTHROPIC_API_KEY });

export async function run(prompt: string) {
  return streamText({
    model: customAnthropic("claude-haiku-4-5"),
    maxSteps: 4,
    tools: {
      getOrder: tool({ description: "Fetch order details" }),
    },
    prompt,
  });
}
