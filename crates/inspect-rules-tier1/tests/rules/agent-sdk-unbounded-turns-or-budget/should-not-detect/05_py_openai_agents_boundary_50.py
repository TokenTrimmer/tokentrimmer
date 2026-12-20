from agents import Agent, Runner

agent = Agent(name="Planner", instructions="Plan tasks.")
result = Runner.run_sync(agent, "Plan sprint", max_turns=50)
