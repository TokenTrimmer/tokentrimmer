import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
const cache_control = { type: "ephemeral" } as const;

await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  system: [
    { type: "text", text: "s1", cache_control: cache_control },
    { type: "text", text: "s2", cache_control: cache_control },
  ],
  messages: [
    { role: "user", content: [{ type: "text", text: "m1", cache_control: cache_control }] },
  ],
});
