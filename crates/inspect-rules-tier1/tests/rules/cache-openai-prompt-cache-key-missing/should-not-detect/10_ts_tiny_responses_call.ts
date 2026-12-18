import OpenAI from "openai";

const client = new OpenAI();

export async function quickPing() {
  return client.responses.create({
    model: "gpt-5.4-mini",
    instructions: "Be concise.",
    input: "Hi",
  });
}
