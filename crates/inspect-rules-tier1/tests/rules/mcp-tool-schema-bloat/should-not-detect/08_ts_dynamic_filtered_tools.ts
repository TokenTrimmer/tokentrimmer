import OpenAI from "openai";

const client = new OpenAI();
export async function run(step: string) {
  return client.chat.completions.create({
    model: "gpt-5.4",
    tools: getCompactTools(step),
    messages: [{ role: "user", content: "hi" }],
  });
}
