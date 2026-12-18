import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  system: [
    { type: "text", text: "s1", cache_control: { type: "ephemeral" } },
    // { type: "text", text: "s2", cache_control: { type: "ephemeral" } },
    /* { type: "text", text: "s3", cache_control: { type: "ephemeral" } }, */
  ],
  messages: [
    { role: "user", content: [{ type: "text", text: "m1", cache_control: { type: "ephemeral" } }] },
    { role: "user", content: [{ type: "text", text: "m2", cache_control: { type: "ephemeral" } }] },
    { role: "user", content: [{ type: "text", text: "m3", cache_control: { type: "ephemeral" } }] },
  ],
});
