import OpenAI from "openai";

const client = new OpenAI();
await client.responses.create({
  model: "gpt-5.4",
  store: false,
  tools: [{ type: "web_search" }],
  max_tool_calls: 20,
  input: "Search",
});
