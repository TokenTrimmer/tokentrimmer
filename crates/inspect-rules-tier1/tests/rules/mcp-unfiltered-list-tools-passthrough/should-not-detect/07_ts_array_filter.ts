import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();

export async function run(mcpClient: any, prompt: string) {
  const { tools } = await mcpClient.listTools();
  const allowed = tools.filter((t: any) => t.name.startsWith("docs_"));
  return client.messages.create({
    model: "claude-sonnet-4-6",
    max_tokens: 1024,
    tools: allowed,
    messages: [{ role: "user", content: prompt }],
  });
}
