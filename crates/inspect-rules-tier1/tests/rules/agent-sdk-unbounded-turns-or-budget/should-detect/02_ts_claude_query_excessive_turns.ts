import { query } from "@anthropic-ai/claude-agent-sdk";

export async function runRefactor() {
  for await (const msg of query({
    prompt: "Refactor payments module",
    options: {
      allowedTools: ["Read", "Edit", "Bash"],
      maxTurns: 80,
    },
  })) {
    console.log(msg);
  }
}
