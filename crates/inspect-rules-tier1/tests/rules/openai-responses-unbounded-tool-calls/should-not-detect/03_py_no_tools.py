from openai import OpenAI

client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    store=False,
    input="No tools passed",
)
