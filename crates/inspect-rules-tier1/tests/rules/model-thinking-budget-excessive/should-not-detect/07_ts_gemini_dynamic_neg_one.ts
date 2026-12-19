import { GoogleGenAI } from "@google/genai";

const ai = new GoogleGenAI({});
await ai.models.generateContent({
  model: "gemini-2.5-pro",
  contents: "hi",
  config: { thinkingConfig: { thinkingBudget: -1 } },
});
