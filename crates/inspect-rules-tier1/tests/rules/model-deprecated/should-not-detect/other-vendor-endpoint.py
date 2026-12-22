from openai import OpenAI

# The model name belongs to whoever runs this endpoint, not to OpenAI.
client = OpenAI(base_url="https://llm.internal.example.com/v1")
client.chat.completions.create(
    model="gpt-4",
    messages=[{"role": "user", "content": "Hello"}],
)
