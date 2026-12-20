import OpenAI from "openai";

const client = new OpenAI();

export async function runTools(prompt: string) {
  return client.responses.create({
    model: "gpt-5.4",
    store: false,
    prompt_cache_key: "run-tools-v1",
    tools: [{ type: "function", name: "get_order", parameters: { type: "object" } }],
    input: prompt,
  });
}
