import OpenAI from "openai";

const client = new OpenAI();

export async function classify(ticket: string) {
  return client.responses.create({
    model: "gpt-5.4-mini",
    store: true,
    input: ticket,
  });
}
