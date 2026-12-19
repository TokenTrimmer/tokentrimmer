const OpenAI = require("openai");
const client = new OpenAI();
const request_id = crypto.randomUUID();
console.log("request_id", request_id);
client.responses.create({
  model: "gpt-5.4",
  prompt_cache_key: "invoice-extractor-v1",
  input: "hi",
});
