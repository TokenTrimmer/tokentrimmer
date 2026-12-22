import uuid
from openai import OpenAI

client = OpenAI()


def chat():
    key = f"chat-{uuid.uuid4()}"
    while True:
        client.responses.create(model="gpt-5.4", prompt_cache_key=key, input=input("> "))
