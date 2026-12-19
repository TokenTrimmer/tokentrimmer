import { AgentExecutor } from "langchain/agents";

export function make(defaults: any, agent: any, tools: any[]) {
  return new AgentExecutor({
    ...defaults,
    agent,
    tools,
  });
}
