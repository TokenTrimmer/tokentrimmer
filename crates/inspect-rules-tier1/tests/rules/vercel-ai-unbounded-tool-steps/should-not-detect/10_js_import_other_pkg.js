const { generateText } = require("./ai");

async function run(prompt) {
  return generateText({
    tools: { lookup: () => null },
    maxSteps: 99,
    prompt,
  });
}
