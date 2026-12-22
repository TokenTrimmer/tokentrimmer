import OpenAI from "openai";

// Still answering, but OpenAI has published a shutdown date.
const client = new OpenAI();
const MODEL = "gpt-4o-mini";
await client.chat.completions.create({
  model: MODEL,
  messages: [{ role: "user", content: "Hello" }],
});
