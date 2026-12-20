from openai import OpenAI

client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    tools=MY_TOOLS,
    **request_kwargs,
)
