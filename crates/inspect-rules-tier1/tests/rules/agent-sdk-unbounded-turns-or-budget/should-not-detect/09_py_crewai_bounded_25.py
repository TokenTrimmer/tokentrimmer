from crewai import Agent

researcher = Agent(
    role="Analyst",
    goal="Review docs",
    backstory="Detail oriented.",
    max_iter=25,
)
