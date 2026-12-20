import { Agent, run } from "@openai/agents";

const support = new Agent({ name: "Support", instructions: "Help customers." });

export async function handleTicket(text: string) {
  return run(support, text);
}
