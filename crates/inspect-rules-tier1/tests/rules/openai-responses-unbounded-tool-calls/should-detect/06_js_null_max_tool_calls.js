const OpenAI = require("openai");
const client = new OpenAI();

async function checkStatus(prompt, myTools) {
  return client.responses.create({
    model: "gpt-5.4",
    store: false,
    prompt_cache_key: "check-status-v1",
    tools: myTools,
    max_tool_calls: null,
    input: prompt,
  });
}
