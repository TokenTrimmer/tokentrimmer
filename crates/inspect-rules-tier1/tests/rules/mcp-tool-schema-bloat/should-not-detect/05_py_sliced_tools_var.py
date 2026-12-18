from openai import OpenAI

client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    store=False,
    tools=MCP_TOOLS[:4],
    input="hi",
)
