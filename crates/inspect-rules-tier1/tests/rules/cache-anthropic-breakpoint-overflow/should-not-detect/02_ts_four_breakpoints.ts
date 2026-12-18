import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  tools: [{ name: "t1", input_schema: {}, cache_control: { type: "ephemeral" } }],
  system: [{ type: "text", text: "sys", cache_control: { type: "ephemeral" } }],
  messages: [
    { role: "user", content: [{ type: "text", text: "u1", cache_control: { type: "ephemeral" } }] },
    { role: "user", content: [{ type: "text", text: "u2", cache_control: { type: "ephemeral" } }] },
  ],
});
