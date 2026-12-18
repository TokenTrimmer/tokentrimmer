from openai import OpenAI

client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-5.4",
    messages=[
        {"role": "system", "content": "cache_control: 1, cache_control: 2"},
        {"role": "user", "content": "cache_control: 3, cache_control: 4, cache_control: 5"},
    ],
)
