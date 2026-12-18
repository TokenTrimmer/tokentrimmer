from openai import OpenAI

client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-5.4",
    tools=[*set(active_tools)],
    messages=[{"role": "user", "content": "Check status"}],
)
