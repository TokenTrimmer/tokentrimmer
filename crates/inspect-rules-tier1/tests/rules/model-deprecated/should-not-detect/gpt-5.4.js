const OpenAI = require("openai");

const client = new OpenAI();
client.chat.completions.create({
  model: "gpt-5.4",
  messages: [{ role: "user", content: "test" }]
});
