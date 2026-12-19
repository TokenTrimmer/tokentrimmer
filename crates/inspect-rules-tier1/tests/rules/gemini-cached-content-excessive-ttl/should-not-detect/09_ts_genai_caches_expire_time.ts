import { GoogleGenAI } from "@google/genai";

const ai = new GoogleGenAI({});
export async function createCache(doc: string, expiresAt: string) {
  return ai.caches.create({
    model: "gemini-2.5-pro",
    config: {
      contents: [doc],
      expireTime: expiresAt,
    },
  });
}
