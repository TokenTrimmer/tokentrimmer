import OpenAI from "openai";

const client = new OpenAI();
await client.chat.completions.create({
  model: "gpt-5.4",
  messages: [{ role: "user", content: "hi" }],
  stream: true,
  ...sharedStreamConfig,
});
