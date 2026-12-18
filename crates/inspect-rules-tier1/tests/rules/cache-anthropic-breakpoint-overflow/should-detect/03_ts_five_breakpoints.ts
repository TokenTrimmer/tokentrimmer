import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();

export async function runAgent() {
  return client.messages.create({
    model: "claude-sonnet-4-6",
    max_tokens: 1024,
    tools: [
      { name: "lookup", input_schema: { type: "object" }, cache_control: { type: "ephemeral" } },
    ],
    system: [
      { type: "text", text: "Policy A", cache_control: { type: "ephemeral" } },
      { type: "text", text: "Policy B", cache_control: { type: "ephemeral" } },
    ],
    messages: [
      { role: "user", content: [{ type: "text", text: "hi", cache_control: { type: "ephemeral" } }] },
      { role: "user", content: [{ type: "text", text: "next", cache_control: { type: "ephemeral" } }] },
    ],
  });
}
