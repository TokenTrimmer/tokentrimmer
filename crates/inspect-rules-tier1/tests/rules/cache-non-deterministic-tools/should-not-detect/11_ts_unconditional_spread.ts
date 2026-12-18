import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
export async function run(baseTools: unknown[], extraTools: unknown[], messages: unknown[]) {
  return client.messages.create({
    model: "claude-sonnet-4-6",
    max_tokens: 512,
    tools: [...baseTools, ...extraTools],
    messages: messages.filter(Boolean),
  });
}
