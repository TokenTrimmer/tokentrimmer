from openai import OpenAI

client = OpenAI()
client.chat.completions.create(
    model="gpt-5-chat-latest",
    max_tokens=512,
    messages=[{"role": "user", "content": "Hello."}],
)
