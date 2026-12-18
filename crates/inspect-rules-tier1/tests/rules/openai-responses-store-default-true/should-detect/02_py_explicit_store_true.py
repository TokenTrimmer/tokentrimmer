from openai import OpenAI

client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    input="Extract invoice line items.",
    store=True,
)
