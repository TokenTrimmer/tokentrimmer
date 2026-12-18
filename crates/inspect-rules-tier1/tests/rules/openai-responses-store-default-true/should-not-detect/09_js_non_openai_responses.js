const responses = { create: (opts) => opts };

function buildReply() {
  return responses.create({ status: 200, body: "ok" });
}

module.exports = { buildReply };
