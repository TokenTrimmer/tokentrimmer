import OpenAI from "openai";

const client = new OpenAI();
export async function ask(prompt: string) {
  return client.responses.create({
    model: "gpt-5.4",
    max_output_tokens: 1024,
    input: prompt,
  });
}
