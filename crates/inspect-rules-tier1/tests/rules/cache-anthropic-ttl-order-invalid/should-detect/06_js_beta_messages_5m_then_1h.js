const Anthropic = require("@anthropic-ai/sdk");

const client = new Anthropic();
async function run(query) {
  return client.beta.messages.create({
    model: "claude-sonnet-4-6",
    max_tokens: 1024,
    tools: [
      { name: "fetch_ticket", input_schema: { type: "object" }, cache_control: { type: "ephemeral", ttl: "5m" } },
    ],
    messages: [
      {
        role: "user",
        content: [{ type: "text", text: query, cache_control: { type: "ephemeral", ttl: "1h" } }],
      },
    ],
  });
}
module.exports = { run };
