import { GoogleGenAI } from "@google/genai";

const ai = new GoogleGenAI({});
await ai.models.generateContent({
  model: "gemini-1.5-pro-001",
  contents: "Hello",
});
