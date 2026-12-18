from openai import OpenAI

client = OpenAI()


def call(prompt: str, retain: bool):
    return client.responses.create(
        model="gpt-5.4",
        input=prompt,
        store=retain,
    )
