const { nanoid } = require("nanoid");
const OpenAI = require("openai");
const client = new OpenAI();

client.chat.completions.create({
  model: "gpt-5.4",
  prompt_cache_key: "worker-" + nanoid(),
  messages: [{ role: "user", content: "hi" }],
});
