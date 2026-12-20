import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
export async function analyze(prompt: string) {
  return client.messages.create({
    model: "claude-opus-4-7",
    max_tokens: 4096,
    system: [{ type: "text", text: "Analyze logs.", cache_control: { type: "ephemeral" } }],
    output_config: { effort: "max" },
    messages: [{ role: "user", content: prompt }],
  });
}
