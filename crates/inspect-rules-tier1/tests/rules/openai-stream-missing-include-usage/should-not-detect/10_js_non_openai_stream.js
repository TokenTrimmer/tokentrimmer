const fakeClient = { chat: { completions: { create: () => {} } } };
fakeClient.chat.completions.create({ model: "local", stream: true });
