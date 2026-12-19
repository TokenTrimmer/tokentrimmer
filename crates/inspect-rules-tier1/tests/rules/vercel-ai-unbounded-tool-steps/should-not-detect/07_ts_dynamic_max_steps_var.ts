import { generateText } from "ai";
import { openai } from "@ai-sdk/openai";

export async function run(prompt: string, tools: any, maxStepsLimit: number) {
  return generateText({
    model: openai("gpt-5.4"),
    tools,
    maxSteps: maxStepsLimit,
    prompt,
  });
}
