from openai import OpenAI

client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-5.4",
    tools=select_active_tools(step),
    messages=[{"role": "user", "content": "hi"}],
)
