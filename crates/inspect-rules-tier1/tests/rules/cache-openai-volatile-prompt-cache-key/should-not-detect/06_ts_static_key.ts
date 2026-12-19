import OpenAI from "openai";

const client = new OpenAI();
await client.chat.completions.create({
  model: "gpt-5.4",
  prompt_cache_key: "code-review-v2",
  messages: [{ role: "user", content: "hi" }],
});
