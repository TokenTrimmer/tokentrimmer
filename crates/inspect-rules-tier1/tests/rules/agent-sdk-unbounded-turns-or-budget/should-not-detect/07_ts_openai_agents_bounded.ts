import { Agent, run } from "@openai/agents";

const agent = new Agent({ name: "Support", instructions: "Help." });
export async function ask(text: string) {
  return run(agent, text, { maxTurns: 20 });
}
