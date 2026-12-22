from datetime import datetime
from openai import OpenAI

client = OpenAI()


def ask(question: str):
    prompt = f"{datetime.now()} You are a helpful assistant."
    return client.responses.create(model="gpt-5.4", instructions=prompt, input=question)
