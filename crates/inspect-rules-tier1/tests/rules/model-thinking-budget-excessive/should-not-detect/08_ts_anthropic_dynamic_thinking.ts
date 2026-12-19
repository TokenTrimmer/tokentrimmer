import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
await client.messages.create({
  model: "claude-opus-4-7",
  max_tokens: 16000,
  thinking: getThinkingConfig(),
  messages: [{ role: "user", content: "hi" }],
});
