import { query } from "@anthropic-ai/claude-agent-sdk";

export async function runWithShared(sharedOptions: any) {
  for await (const msg of query({ prompt: "Check build", options: sharedOptions })) {
    console.log(msg);
  }
}
