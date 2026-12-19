import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
await client.messages.create({
  model: "claude-opus-4-7",
  max_tokens: 40000,
  thinking: { type: "enabled", budget_tokens: 32000 },
  messages: [{ role: "user", content: "Design the protocol." }],
});
