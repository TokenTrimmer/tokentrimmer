import OpenAI from "openai";

const client = new OpenAI();

export async function run(input: string, store: boolean) {
  return client.responses.create({
    model: "gpt-5.4",
    input,
    store,
  });
}
