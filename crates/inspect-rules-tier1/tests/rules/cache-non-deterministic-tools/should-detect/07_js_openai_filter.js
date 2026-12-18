const OpenAI = require("openai");
const client = new OpenAI();

async function respond(allTools, allowed, prompt) {
  return client.responses.create({
    model: "gpt-5.4",
    tools: allTools.filter((t) => allowed.has(t.name)),
    input: prompt,
  });
}
