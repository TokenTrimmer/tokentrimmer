from openai import OpenAI

client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    tools=[t for t in ALL_TOOLS if t["name"] in allowed_names],
    input="Summarize latest events",
)
