import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
export async function ask(doc: string) {
  return client.messages.create({
    model: "claude-sonnet-4-6",
    max_tokens: 2048,
    system: [{ type: "text", text: "System prompt", cache_control: { type: "ephemeral" } }],
    messages: [
      {
        role: "user",
        content: [{ type: "text", text: doc, cache_control: { type: "ephemeral", ttl: "1h" } }],
      },
    ],
  });
}
