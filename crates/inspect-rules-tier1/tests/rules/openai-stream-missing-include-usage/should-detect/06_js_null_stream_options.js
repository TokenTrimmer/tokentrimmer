const OpenAI = require("openai");
const client = new OpenAI();

async function run() {
  return client.chat.completions.create({
    model: "gpt-5.4",
    messages: [{ role: "user", content: "hi" }],
    stream: true,
    stream_options: null,
  });
}
