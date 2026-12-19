const Anthropic = require("@anthropic-ai/sdk");
const client = new Anthropic();

client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 512,
  messages: [
    {
      role: "user",
      content: [
        { type: "text", text: "Short static instructions.", cache_control: { type: "ephemeral" } },
      ],
    },
  ],
});
