import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
await client.messages.create({
  model: "claude-opus-4-7",
  max_tokens: 4096,
  output_config: { effort: "medium" },
  messages: [{ role: "user", content: "hi" }],
});
