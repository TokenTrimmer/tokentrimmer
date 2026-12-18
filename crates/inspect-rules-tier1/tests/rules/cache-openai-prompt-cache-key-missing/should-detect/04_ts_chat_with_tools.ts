import OpenAI from "openai";

const client = new OpenAI();

export async function runAgent(messages: OpenAI.ChatCompletionMessageParam[], tools: OpenAI.ChatCompletionTool[]) {
  return client.chat.completions.create({
    model: "gpt-5.4",
    tools,
    messages,
  });
}
