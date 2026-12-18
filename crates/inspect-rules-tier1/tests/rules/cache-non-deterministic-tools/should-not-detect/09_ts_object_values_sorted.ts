import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
export async function run(toolMap: Record<string, { name: string }>, messages: unknown[]) {
  return client.messages.create({
    model: "claude-sonnet-4-6",
    max_tokens: 1024,
    tools: Object.values(toolMap).sort((a, b) => a.name.localeCompare(b.name)),
    messages,
  });
}
