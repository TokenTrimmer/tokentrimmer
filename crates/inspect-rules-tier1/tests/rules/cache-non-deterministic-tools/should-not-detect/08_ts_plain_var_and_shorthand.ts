import OpenAI from "openai";

const client = new OpenAI();
export async function run(tools: unknown[], messages: unknown[]) {
  await client.chat.completions.create({
    model: "gpt-5.4",
    tools: TOOLS,
    messages,
  });
  await client.responses.create({
    model: "gpt-5.4",
    tools,
    input: "hi",
  });
}
