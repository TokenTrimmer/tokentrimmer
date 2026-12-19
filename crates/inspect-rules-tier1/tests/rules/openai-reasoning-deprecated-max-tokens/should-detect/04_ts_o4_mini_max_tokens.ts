import OpenAI from "openai";

const client = new OpenAI();

export async function verify(prompt: string) {
  return client.chat.completions.create({
    model: "o4-mini",
    max_tokens: 1024,
    messages: [{ role: "user", content: prompt }],
  });
}
