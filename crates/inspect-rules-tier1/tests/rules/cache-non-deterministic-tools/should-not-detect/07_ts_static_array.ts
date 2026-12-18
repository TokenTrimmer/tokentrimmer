import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 512,
  tools: [toolA, toolB],
  messages: [{ role: "user", content: "hi" }],
});
