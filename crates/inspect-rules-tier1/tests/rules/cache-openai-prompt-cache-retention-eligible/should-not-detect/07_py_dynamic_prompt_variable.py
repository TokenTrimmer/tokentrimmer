from openai import OpenAI

client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    instructions=VERY_LONG_SYSTEM_PROMPT,
    input="hi",
)
