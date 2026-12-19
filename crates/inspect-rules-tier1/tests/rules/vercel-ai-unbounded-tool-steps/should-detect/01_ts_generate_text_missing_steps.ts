import { generateText, tool } from "ai";
import { openai } from "@ai-sdk/openai";

export async function runAgent(prompt: string) {
  return generateText({
    model: openai("gpt-5.4"),
    tools: {
      searchDocs: tool({ description: "Search internal docs" }),
    },
    prompt,
  });
}
