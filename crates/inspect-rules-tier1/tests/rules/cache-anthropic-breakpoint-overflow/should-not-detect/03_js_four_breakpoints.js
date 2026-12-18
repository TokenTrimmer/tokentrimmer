const Anthropic = require("@anthropic-ai/sdk");

const client = new Anthropic();
client.messages.stream({
  model: "claude-sonnet-4-6",
  max_tokens: 512,
  system: [
    { type: "text", text: "sys1", cache_control: { type: "ephemeral" } },
    { type: "text", text: "sys2", cache_control: { type: "ephemeral" } },
  ],
  messages: [
    { role: "user", content: [{ type: "text", text: "m1", cache_control: { type: "ephemeral" } }] },
    { role: "user", content: [{ type: "text", text: "m2", cache_control: { type: "ephemeral" } }] },
  ],
});
