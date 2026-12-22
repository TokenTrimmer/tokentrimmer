import OpenAI from "openai";

const client = new OpenAI();

export function ask(input: string, cacheKey?: string) {
  return client.responses.create({
    model: "gpt-5.4",
    prompt_cache_key: cacheKey ?? crypto.randomUUID(),
    input,
  });
}
