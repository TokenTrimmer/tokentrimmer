const responses = require("./local-responses");
responses.create({
  tools: [{ type: "web_search" }],
  input: "Not OpenAI SDK",
});
