import { AgentExecutor } from "langchain/agents";

export function makeExecutor(agent: any, tools: any[]) {
  return new AgentExecutor({
    agent,
    tools,
    verbose: false,
  });
}
