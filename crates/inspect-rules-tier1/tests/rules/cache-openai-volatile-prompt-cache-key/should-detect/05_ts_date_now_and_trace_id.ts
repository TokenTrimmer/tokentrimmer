import OpenAI from "openai";

const client = new OpenAI();
export async function run(trace_id: string) {
  return client.chat.completions.create({
    model: "gpt-5.4",
    prompt_cache_key: `chat-${trace_id}-${Date.now()}`,
    messages: [{ role: "user", content: "hi" }],
  });
}
