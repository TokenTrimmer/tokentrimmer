const Anthropic = require("@anthropic-ai/sdk");

const client = new Anthropic();
// cache_control: { type: "ephemeral", ttl: "1h" }
client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 512,
  system: [{ type: "text", text: "Policy", cache_control: { type: "ephemeral", ttl: "5m" } }],
  messages: [{ role: "user", content: "hi" }],
});
