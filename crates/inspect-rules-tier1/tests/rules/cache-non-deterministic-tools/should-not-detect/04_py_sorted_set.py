from openai import OpenAI

client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    tools=sorted(set(tool_names)),
    input="Hello",
)
