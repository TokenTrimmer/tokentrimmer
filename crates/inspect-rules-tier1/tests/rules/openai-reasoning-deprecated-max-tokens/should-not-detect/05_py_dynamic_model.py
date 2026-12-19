from openai import OpenAI

client = OpenAI()

def run(model_name: str, text: str):
    return client.chat.completions.create(
        model=model_name,
        max_tokens=512,
        messages=[{"role": "user", "content": text}],
    )
