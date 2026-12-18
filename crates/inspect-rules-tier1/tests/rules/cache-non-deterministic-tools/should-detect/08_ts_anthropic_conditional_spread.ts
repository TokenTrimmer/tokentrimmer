import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();

export async function streamTurn(baseTools: unknown[], adminTools: unknown[], isAdmin: boolean, messages: unknown[]) {
  return client.messages.stream({
    model: "claude-sonnet-4-6",
    max_tokens: 1024,
    tools: [...baseTools, ...(isAdmin ? adminTools : [])],
    messages,
  });
}
