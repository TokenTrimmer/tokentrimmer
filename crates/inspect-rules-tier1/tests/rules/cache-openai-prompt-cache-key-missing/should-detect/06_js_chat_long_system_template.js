const OpenAI = require("openai");

const client = new OpenAI();

async function summarizeContract(text) {
  return client.chat.completions.create({
    model: "gpt-5.4",
    messages: [
      {
        role: "system",
        content: `You extract renewal dates, liability caps, data-retention clauses,
subprocessor notification windows, and termination notice periods from SaaS vendor
agreements. Normalize every date to ISO-8601, quote the exact section reference for
each extracted term, flag auto-renewal notice deadlines shorter than 60 days, and
explicitly mark missing clauses as not_specified instead of guessing. Keep the final
JSON strictly valid with no markdown fences or trailing commentary.`,
      },
      { role: "user", content: text },
    ],
  });
}

module.exports = { summarizeContract };
