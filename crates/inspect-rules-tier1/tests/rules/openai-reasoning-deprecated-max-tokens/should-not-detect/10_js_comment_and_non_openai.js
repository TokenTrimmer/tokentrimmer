// Example: chat.completions.create({ model: "o3", max_tokens: 512 })
const mockClient = {
  chat: { completions: { create: (opts) => opts } },
};
mockClient.chat.completions.create({
  model: "o3",
  max_tokens: 512,
});
