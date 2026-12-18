import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 512,
  system: [{ type: "text", text: "Helpful assistant", cache_control: { type: "ephemeral" } }],
  messages: [{ role: "user", content: "Summarize this." }],
});
