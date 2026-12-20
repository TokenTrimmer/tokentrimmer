import { query } from "@anthropic-ai/claude-agent-sdk";

export async function runWithSpread(baseOpts: any) {
  return query({
    prompt: "Check tests",
    options: { ...baseOpts, allowedTools: ["Read"] },
  });
}
