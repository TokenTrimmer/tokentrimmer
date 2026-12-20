from crewai import Agent

researcher = Agent(
    role="Senior Analyst",
    goal="Summarize quarterly reports",
    backstory="Experienced financial researcher.",
)
