from openai import OpenAI

client = OpenAI()
stream = client.chat.completions.create(
    model="gpt-5.4",
    messages=[{"role": "user", "content": "Stream a haiku."}],
    stream=True,
)
