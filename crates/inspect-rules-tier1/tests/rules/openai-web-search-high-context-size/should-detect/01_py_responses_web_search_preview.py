from openai import OpenAI

client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    store=False,
    prompt_cache_key="search-v1",
    max_tool_calls=5,
    tools=[{"type": "web_search_preview", "search_context_size": "high"}],
    input="Summarize latest AI benchmarks.",
)
