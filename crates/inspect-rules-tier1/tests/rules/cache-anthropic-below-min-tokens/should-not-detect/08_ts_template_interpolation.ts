import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
await client.messages.create({
  model: "claude-opus-4-7",
  max_tokens: 1024,
  system: [{ type: "text", text: `Prefix: ${bigKnowledgeBase}`, cache_control: { type: "ephemeral" } }],
  messages: [{ role: "user", content: q }],
});
