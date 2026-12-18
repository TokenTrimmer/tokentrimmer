import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
export function streamAnswer(question: string) {
  return client.messages.stream({
    model: "claude-sonnet-4-6",
    max_tokens: 1024,
    system: [
      { type: "text", text: "Part A", cache_control: { type: "ephemeral", ttl: "5m" } },
      { type: "text", text: "Part B", cache_control: { type: "ephemeral", ttl: "1h" } },
    ],
    messages: [{ role: "user", content: question }],
  });
}
