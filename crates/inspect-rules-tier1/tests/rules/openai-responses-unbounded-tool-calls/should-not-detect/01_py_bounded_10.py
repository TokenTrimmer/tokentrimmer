from openai import OpenAI

client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    store=False,
    tools=[{"type": "web_search_preview"}],
    max_tool_calls=10,
    input="Latest docs",
)
