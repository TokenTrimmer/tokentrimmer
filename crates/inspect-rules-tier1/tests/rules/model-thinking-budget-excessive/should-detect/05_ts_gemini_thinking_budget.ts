import { GoogleGenAI } from "@google/genai";

const ai = new GoogleGenAI({});
await ai.models.generateContent({
  model: "gemini-2.5-pro",
  contents: "Explain the deadlock.",
  config: {
    thinkingConfig: {
      thinkingBudget: 20000,
    },
  },
});
