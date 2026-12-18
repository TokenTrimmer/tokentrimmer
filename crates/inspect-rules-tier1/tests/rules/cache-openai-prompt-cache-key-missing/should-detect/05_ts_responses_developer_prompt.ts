import OpenAI from "openai";

const client = new OpenAI();

export async function reviewPullRequest(diff: string) {
  return client.responses.create({
    model: "gpt-5.4",
    input: [
      {
        role: "developer",
        content: `You are an automated code reviewer focusing on API backward compatibility,
database migration safety, and prompt-cache prefix stability. Inspect every changed
handler for breaking header changes, missing authentication checks, unbounded loops,
or accidental cache-key drift. Always cross-check response schemas, error envelopes,
and streaming SSE frame contracts against the documented invariants before approving.
Report only concrete, verifiable issues with file paths and remediation steps; avoid
stylistic nitpicks or speculative refactors.`,
      },
      { role: "user", content: diff },
    ],
  });
}
