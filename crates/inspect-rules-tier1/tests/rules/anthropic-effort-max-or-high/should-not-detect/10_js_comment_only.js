const Anthropic = require("@anthropic-ai/sdk");
// client.messages.create({ output_config: { effort: "max" } });
const client = new Anthropic();
client.messages.create({ model: "claude-sonnet-4-6", max_tokens: 512, messages: [] });
