import OpenAI from "openai";

const client = new OpenAI();
await client.responses.create({
  model: "gpt-5.4",
  prompt_cache_key: `triage-${crypto.randomUUID()}`,
  input: "Summarize.",
});
