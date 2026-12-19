const OpenAI = require("openai");
const client = new OpenAI();

async function summarize(text) {
  return client.chat.completions.create({
    model: 'gpt-5-mini',
    'max_tokens': 512,
    messages: [{ role: 'user', content: text }],
  });
}
