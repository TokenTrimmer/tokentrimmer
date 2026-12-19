import { AgentExecutor } from "langchain/agents";

export const executor = new AgentExecutor({
  agent,
  tools,
  maxIterations: 12,
});
