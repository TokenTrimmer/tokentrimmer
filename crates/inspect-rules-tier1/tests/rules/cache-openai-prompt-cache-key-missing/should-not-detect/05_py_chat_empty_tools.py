from openai import OpenAI

client = OpenAI()


def simple_reply(text: str):
    return client.chat.completions.create(
        model="gpt-5.4-mini",
        tools=[],
        messages=[{"role": "user", "content": text}],
    )
