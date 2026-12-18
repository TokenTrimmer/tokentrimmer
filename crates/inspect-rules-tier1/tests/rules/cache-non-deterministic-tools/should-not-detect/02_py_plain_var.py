from openai import OpenAI

client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-5.4",
    tools=MY_TOOLS,
    messages=[{"role": "user", "content": "Hello"}],
)
