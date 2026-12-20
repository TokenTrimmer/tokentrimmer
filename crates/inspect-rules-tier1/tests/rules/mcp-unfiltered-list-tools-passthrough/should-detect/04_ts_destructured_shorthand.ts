import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();

export async function run(mcpClient: any, prompt: string) {
  const { tools } = await mcpClient.listTools();
  return client.messages.create({
    model: "claude-sonnet-4-6",
    max_tokens: 1024,
    tools,
    messages: [{ role: "user", content: prompt }],
  });
}
