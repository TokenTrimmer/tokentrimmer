import { generateText } from "ai";
import { openai } from "@ai-sdk/openai";

export async function deepAgent(prompt: string, tools: Record<string, any>) {
  return generateText({
    model: openai("gpt-5.4"),
    tools,
    maxSteps: 50,
    prompt,
  });
}
