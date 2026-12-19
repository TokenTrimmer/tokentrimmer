import { streamText } from "ai";
import { openai } from "@ai-sdk/openai";

export async function streamAgent(prompt: string, agentTools: Record<string, any>) {
  return streamText({
    model: openai("gpt-5.4"),
    tools: agentTools,
    prompt,
  });
}
