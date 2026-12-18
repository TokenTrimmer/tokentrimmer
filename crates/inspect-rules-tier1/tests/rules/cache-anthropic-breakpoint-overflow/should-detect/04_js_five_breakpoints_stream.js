const Anthropic = require("@anthropic-ai/sdk");

const client = new Anthropic();

async function streamReply() {
  return client.messages.stream({
    model: "claude-sonnet-4-6",
    max_tokens: 1024,
    system: [
      { type: "text", text: "S1", cache_control: { type: "ephemeral" } },
      { type: "text", text: "S2", cache_control: { type: "ephemeral" } },
      { type: "text", text: "S3", cache_control: { type: "ephemeral" } },
    ],
    messages: [
      { role: "user", content: [{ type: "text", text: "M1", cache_control: { type: "ephemeral" } }] },
      { role: "user", content: [{ type: "text", text: "M2", cache_control: { type: "ephemeral" } }] },
    ],
  });
}
