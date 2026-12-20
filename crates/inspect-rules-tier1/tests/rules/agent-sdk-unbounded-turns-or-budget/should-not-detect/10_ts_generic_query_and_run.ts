import { query } from "./db";
import { run } from "./job-runner";

export async function execute(task: any) {
  await query({ prompt: "SELECT 1", options: { timeoutMs: 1000 } });
  return run(task, "payload");
}
