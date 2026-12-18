import OpenAI from "openai";

const client = new OpenAI();
const resp = await client.responses.create({
  model: "gpt-5.4",
  reasoning: { effort: "high" },
  input: "Summarize the document.",
});
