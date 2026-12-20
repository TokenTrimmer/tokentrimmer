from agents import Agent, Runner

triage = Agent(name="Triage", instructions="Route support tickets.")
result = Runner.run_sync(triage, "Reset my billing address")
