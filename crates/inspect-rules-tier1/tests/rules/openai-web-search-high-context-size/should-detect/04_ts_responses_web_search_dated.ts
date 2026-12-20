import OpenAI from "openai";

const client = new OpenAI();
export async function lookup(q: string) {
  return client.responses.create({
    model: "gpt-5.4",
    store: false,
    prompt_cache_key: "lookup-v1",
    max_tool_calls: 5,
    tools: [{ type: "web_search_preview_2025_03_11", search_context_size: "high" }],
    input: q,
  });
}
