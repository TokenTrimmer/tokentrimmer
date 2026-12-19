from openai import OpenAI

client = OpenAI()
client.chat.completions.create(
    model="gpt-5.4-mini",
    messages=[{"role": "user", "content": "Explain caching."}],
    stream=True,
    stream_options={"include_usage": False},
)
