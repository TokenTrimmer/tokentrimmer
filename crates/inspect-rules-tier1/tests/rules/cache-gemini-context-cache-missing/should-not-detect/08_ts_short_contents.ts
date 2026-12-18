import { GoogleGenAI } from "@google/genai";

const ai = new GoogleGenAI({});
export async function ping() {
  return ai.models.generateContent({
    model: "gemini-3.5-flash",
    contents: "Say hello.",
  });
}
