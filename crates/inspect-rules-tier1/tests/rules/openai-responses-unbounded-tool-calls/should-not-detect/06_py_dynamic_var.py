from openai import OpenAI

client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    store=False,
    tools=MY_TOOLS,
    max_tool_calls=configured_limit,
    input="Dynamic cap",
)
