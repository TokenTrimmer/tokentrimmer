import OpenAI from "openai";

const client = new OpenAI();
await client.responses.create({
  ...defaultOptions,
  model: "gpt-5.4",
  tools: myTools,
  input: "Spread options",
});
