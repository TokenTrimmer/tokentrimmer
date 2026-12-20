import { Agent, run } from "@openai/agents";

const agent = new Agent({ name: "Support", instructions: "Help." });
export async function ask(text: string, runOpts: any) {
  return run(agent, text, runOpts);
}
