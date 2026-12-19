import OpenAI from "openai";

const client = new OpenAI();
export async function ask(prompt: string) {
  return client.chat.completions.create({
    model: "gpt-5.4",
    max_completion_tokens: 1024,
    messages: [{ role: "user", content: prompt }],
  });
}
