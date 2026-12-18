import OpenAI from "openai";

const client = new OpenAI();

export async function summarize(text: string) {
  return client.responses.create({
    model: "gpt-5.4",
    input: text,
    store: false,
  });
}
