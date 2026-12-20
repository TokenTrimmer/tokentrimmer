const OpenAI = require("openai");
const client = new OpenAI();

async function run(mcpClient, prompt) {
  const { tools: allTools } = await mcpClient.listTools();
  return client.responses.create({
    model: "gpt-5.4",
    store: false,
    max_tool_calls: 5,
    tools: allTools,
    input: prompt,
  });
}
