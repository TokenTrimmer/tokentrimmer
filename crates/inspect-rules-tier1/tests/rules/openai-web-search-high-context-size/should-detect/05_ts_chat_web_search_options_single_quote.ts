import OpenAI from "openai";

const client = new OpenAI();
export async function searchChat(q: string) {
  return client.chat.completions.create({
    model: "gpt-4o-search-preview",
    max_tokens: 512,
    web_search_options: { search_context_size: 'high' },
    messages: [{ role: "user", content: q }],
  });
}
