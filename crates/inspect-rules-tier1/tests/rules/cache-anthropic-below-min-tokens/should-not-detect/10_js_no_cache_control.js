const Anthropic = require("@anthropic-ai/sdk");
const client = new Anthropic();
client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  system: [{ type: "text", text: "Be brief." }],
  messages: [{ role: "user", content: "hi" }],
});
