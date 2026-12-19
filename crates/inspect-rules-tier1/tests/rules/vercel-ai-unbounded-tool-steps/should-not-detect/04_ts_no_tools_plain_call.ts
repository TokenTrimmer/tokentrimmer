import { generateText } from "ai";
import { openai } from "@ai-sdk/openai";

export async function summarize(prompt: string) {
  return generateText({
    model: openai("gpt-5.4"),
    prompt,
  });
}
