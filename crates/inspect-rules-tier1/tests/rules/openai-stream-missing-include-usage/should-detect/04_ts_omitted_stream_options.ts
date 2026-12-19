import OpenAI from "openai";

const client = new OpenAI();
export async function streamReply(prompt: string) {
  return client.chat.completions.create({
    model: "gpt-5.4",
    messages: [{ role: "user", content: prompt }],
    stream: true,
  });
}
