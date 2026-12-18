from openai import OpenAI

client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-5.4",
    tools=STATIC_TOOLS,
    messages=[m for m in history if m["role"] != "debug"],
)
