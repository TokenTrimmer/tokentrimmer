import { generateText, tool } from "ai";
import { openai } from "@ai-sdk/openai";

export async function run(prompt: string) {
  return generateText({
    model: openai("gpt-5.4"),
    tools: { weather: tool({ description: "Get weather" }) },
    maxSteps: 10,
    prompt,
  });
}
