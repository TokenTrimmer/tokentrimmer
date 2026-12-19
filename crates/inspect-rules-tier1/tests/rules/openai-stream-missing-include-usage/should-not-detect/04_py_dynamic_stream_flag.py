from openai import OpenAI

client = OpenAI()
def call(should_stream: bool):
    return client.chat.completions.create(
        model="gpt-5.4",
        messages=[{"role": "user", "content": "hi"}],
        stream=should_stream,
    )
