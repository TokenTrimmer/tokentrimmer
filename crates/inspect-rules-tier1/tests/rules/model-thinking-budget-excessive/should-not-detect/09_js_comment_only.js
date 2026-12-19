import Anthropic from "@anthropic-ai/sdk";
// thinking: { type: "enabled", budget_tokens: 64000 }
const client = new Anthropic();
client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  messages: [{ role: "user", content: "hi" }],
});
