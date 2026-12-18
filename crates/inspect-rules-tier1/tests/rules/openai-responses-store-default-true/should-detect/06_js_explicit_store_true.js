const OpenAI = require("openai");

const client = new OpenAI();

async function ask(input) {
  return client.responses.create({
    model: "gpt-5.4",
    input,
    store: true,
  });
}

module.exports = { ask };
