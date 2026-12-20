from openai import OpenAI

client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-4o-search-preview",
    max_tokens=512,
    web_search_options={"search_context_size": "high"},
    messages=[{"role": "user", "content": "What happened today?"}],
)
