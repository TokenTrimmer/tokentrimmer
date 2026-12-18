export async function callAnthropicRaw(apiKey: string) {
  return fetch("https://api.anthropic.com/v1/messages", {
    method: "POST",
    headers: { "x-api-key": apiKey, "content-type": "application/json" },
    body: JSON.stringify({
      model: "claude-sonnet-4-6",
      max_tokens: 1024,
      system: [
        { type: "text", text: "a", cache_control: { type: "ephemeral" } },
        { type: "text", text: "b", cache_control: { type: "ephemeral" } },
      ],
      messages: [
        { role: "user", content: [{ type: "text", text: "1", cache_control: { type: "ephemeral" } }] },
        { role: "user", content: [{ type: "text", text: "2", cache_control: { type: "ephemeral" } }] },
        { role: "user", content: [{ type: "text", text: "3", cache_control: { type: "ephemeral" } }] },
      ],
    }),
  });
}
