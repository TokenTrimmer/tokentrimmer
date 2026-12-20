const { Agent, run } = require("@openai/agents");

const support = new Agent({ name: "Support", instructions: "Help customers." });

async function handleTicket(text) {
  return run(support, text, { maxTurns: 100 });
}
