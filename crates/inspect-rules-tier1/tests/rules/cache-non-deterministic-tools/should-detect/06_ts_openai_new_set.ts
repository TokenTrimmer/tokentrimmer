import OpenAI from "openai";

const client = new OpenAI();

export async function ask(candidateTools: unknown[], messages: unknown[]) {
  return client.chat.completions.create({
    model: "gpt-5.4",
    tools: [...new Set(candidateTools)],
    messages,
  });
}
