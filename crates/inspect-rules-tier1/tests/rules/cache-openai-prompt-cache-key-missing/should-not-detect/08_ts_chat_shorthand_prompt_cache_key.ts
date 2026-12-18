import OpenAI from "openai";

const client = new OpenAI();

export async function runAgentShorthand(
  messages: OpenAI.ChatCompletionMessageParam[],
  tools: OpenAI.ChatCompletionTool[],
  prompt_cache_key: string,
) {
  return client.chat.completions.create({
    model: "gpt-5.4",
    tools,
    messages,
    prompt_cache_key,
  });
}
