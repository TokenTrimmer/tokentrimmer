import OpenAI from "openai";

const client = new OpenAI();
export async function run() {
  return client.chat.completions.create({
    model: "gpt-5.4",
    tools: [
    { type: "function", function: { name: "mcp_tool_0", description: "Execute MCP tool 0 xxxxxxxxxxxx", parameters: { type: "object" } } },
    { type: "function", function: { name: "mcp_tool_1", description: "Execute MCP tool 1 xxxxxxxxxxxx", parameters: { type: "object" } } },
    { type: "function", function: { name: "mcp_tool_2", description: "Execute MCP tool 2 xxxxxxxxxxxx", parameters: { type: "object" } } },
    { type: "function", function: { name: "mcp_tool_3", description: "Execute MCP tool 3 xxxxxxxxxxxx", parameters: { type: "object" } } }
    ],
    messages: [{ role: "user", content: "hi" }],
  });
}
