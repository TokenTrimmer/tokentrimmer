from openai import OpenAI

client = OpenAI()

def review(text: str):
    return client.chat.completions.create(
        **{
            "model": "gpt-5.4",
            "max_tokens": 512,
            "messages": [{"role": "user", "content": text}],
        }
    )
