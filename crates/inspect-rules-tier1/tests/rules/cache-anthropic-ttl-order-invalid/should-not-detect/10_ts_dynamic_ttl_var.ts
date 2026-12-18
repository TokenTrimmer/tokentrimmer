import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
export async function ask(ttl: string) {
  return client.messages.create({
    model: "claude-sonnet-4-6",
    max_tokens: 512,
    tools: [{ name: "t1", input_schema: {}, cache_control: { type: "ephemeral", ttl } }],
    system: [{ type: "text", text: "Policy", cache_control: { type: "ephemeral", ttl: "1h" } }],
    messages: [{ role: "user", content: "hi" }],
  });
}
