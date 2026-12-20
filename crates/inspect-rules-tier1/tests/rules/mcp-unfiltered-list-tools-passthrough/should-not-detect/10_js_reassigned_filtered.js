const OpenAI = require("openai");
const client = new OpenAI();

async function run(mcpClient, prompt) {
  let { tools } = await mcpClient.listTools();
  tools = tools.filter((t) => t.name !== "drop_database");
  return client.chat.completions.create({
    model: "gpt-5.4",
    tools,
    messages: [{ role: "user", content: prompt }],
  });
}
