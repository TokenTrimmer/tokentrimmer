const { GoogleGenAI } = require("@google/genai");

const ai = new GoogleGenAI({});

async function createCache(doc) {
  return ai.caches.create({
    model: "gemini-2.5-pro",
    config: {
      contents: [doc],
      systemInstruction: "You are a code reviewer.",
    },
  });
}
