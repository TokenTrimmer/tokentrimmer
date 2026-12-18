const Anthropic = require("@anthropic-ai/sdk");

const client = new Anthropic();

async function askClaude(messages, tools) {
  return client.messages.create({
    model: "claude-sonnet-4-6",
    max_tokens: 1024,
    tools,
    system: "You are a helpful coding assistant.",
    messages,
  });
}

module.exports = { askClaude };
