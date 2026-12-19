from openai import OpenAI

client = OpenAI()
client.chat.completions.create(
    model="gpt-5.4",
    messages=[{"role": "user", "content": "hi"}],
    stream=True,
    **extra_opts,
)
