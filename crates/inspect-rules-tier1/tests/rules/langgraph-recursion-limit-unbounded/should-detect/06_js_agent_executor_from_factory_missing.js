const { AgentExecutor } = require("langchain/agents");

function makeExecutor(agent, tools) {
  return AgentExecutor.fromAgentAndTools({
    agent,
    tools,
  });
}
