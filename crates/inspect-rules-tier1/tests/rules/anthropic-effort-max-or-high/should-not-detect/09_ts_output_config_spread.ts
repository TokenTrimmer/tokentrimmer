import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
await client.messages.create({
  model: "claude-opus-4-7",
  max_tokens: 4096,
  output_config: { ...defaults, effort: "high" },
  messages: [{ role: "user", content: "hi" }],
});
