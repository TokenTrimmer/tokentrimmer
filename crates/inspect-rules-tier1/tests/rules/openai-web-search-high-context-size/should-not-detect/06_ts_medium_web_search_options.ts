import OpenAI from "openai";

const client = new OpenAI();
await client.chat.completions.create({
  model: "gpt-4o-search-preview",
  web_search_options: { search_context_size: "medium" },
  messages: [{ role: "user", content: "hi" }],
});
