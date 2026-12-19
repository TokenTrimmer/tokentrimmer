const { generateText } = require("ai");
const { openai } = require("@ai-sdk/openai");

async function answer(prompt, tools) {
  return generateText({
    model: openai("gpt-5.4"),
    tools,
    prompt,
  });
}
