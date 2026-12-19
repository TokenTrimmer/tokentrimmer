import { generateText } from "./local-llm";

export async function run(prompt: string) {
  return generateText({
    tools: { search: () => "ok" },
    prompt,
  });
}
