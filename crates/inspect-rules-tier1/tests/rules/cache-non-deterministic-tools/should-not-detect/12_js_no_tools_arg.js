const OpenAI = require("openai");
const client = new OpenAI();

async function chat(messages) {
  return client.chat.completions.create({
    model: "gpt-5.4",
    messages: messages.filter((m) => m.content.length > 0),
  });
}
