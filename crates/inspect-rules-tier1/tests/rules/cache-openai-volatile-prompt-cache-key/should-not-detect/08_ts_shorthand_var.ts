import OpenAI from "openai";

const client = new OpenAI();
const prompt_cache_key = "billing-v1";
await client.responses.create({
  model: "gpt-5.4",
  prompt_cache_key,
  input: "hi",
});
