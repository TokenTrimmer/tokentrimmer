import OpenAI from "openai";

const client = new OpenAI();

export async function plan(task: string) {
  return client.chat.completions.create({
    model: "gpt-6",
    max_tokens: 4096,
    messages: [{ role: "user", content: task }],
  });
}
