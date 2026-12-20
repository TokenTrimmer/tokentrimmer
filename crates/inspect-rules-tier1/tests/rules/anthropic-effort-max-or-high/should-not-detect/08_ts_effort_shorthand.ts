import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();
export async function ask(effort: "low" | "medium" | "high") {
  return client.messages.create({
    model: "claude-opus-4-7",
    max_tokens: 4096,
    output_config: { effort },
    messages: [{ role: "user", content: "hi" }],
  });
}
