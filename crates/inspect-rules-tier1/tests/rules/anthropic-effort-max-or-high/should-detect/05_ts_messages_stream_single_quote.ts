import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
export function streamPlan(prompt: string) {
  return client.messages.stream({
    model: "claude-opus-4-7",
    max_tokens: 4096,
    system: [{ type: "text", text: "Plan work.", cache_control: { type: "ephemeral" } }],
    output_config: { effort: 'high' },
    messages: [{ role: "user", content: prompt }],
  });
}
