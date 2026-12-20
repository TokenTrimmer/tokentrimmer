import OpenAI from "openai";

const client = new OpenAI();

export async function deepSearch(prompt: string, tools: OpenAI.Responses.Tool[]) {
  return client.responses.create({
    model: "gpt-5.4",
    store: false,
    prompt_cache_key: "deep-search-v1",
    tools,
    max_tool_calls: 50,
    input: prompt,
  });
}
