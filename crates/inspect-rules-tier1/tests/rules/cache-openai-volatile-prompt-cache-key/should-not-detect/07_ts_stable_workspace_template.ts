import OpenAI from "openai";

const client = new OpenAI();
export function ask(workspaceId: string) {
  return client.responses.create({
    model: "gpt-5.4",
    prompt_cache_key: `billing-${workspaceId}-v1`,
    input: "hi",
  });
}
