const { GoogleGenerativeAI } = require("@google/generative-ai");
const genAI = new GoogleGenerativeAI(process.env.GEMINI_API_KEY);
const model = genAI.getGenerativeModel({ model: "gemini-2.5-pro" });
model.generateContent({
  contents: [{ role: "user", parts: [{ text: "Audit this." }] }],
  generationConfig: {
    thinkingConfig: { thinkingBudget: 16384 },
  },
});
