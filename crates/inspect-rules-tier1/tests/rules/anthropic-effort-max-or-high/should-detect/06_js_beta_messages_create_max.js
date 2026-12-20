const Anthropic = require("@anthropic-ai/sdk");
const client = new Anthropic();

async function run(prompt) {
  return client.beta.messages.create({
    model: "claude-opus-4-7",
    max_tokens: 4096,
    system: [{ type: "text", text: "Audit diff.", cache_control: { type: "ephemeral" } }],
    output_config: { effort: "max" },
    messages: [{ role: "user", content: prompt }],
  });
}
