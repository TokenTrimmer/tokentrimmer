from openai import OpenAI

client = OpenAI()
STREAM_OPTS = {"include_usage": True}
client.chat.completions.create(
    model="gpt-5.4",
    messages=[{"role": "user", "content": "hi"}],
    stream=True,
    stream_options=STREAM_OPTS,
)
