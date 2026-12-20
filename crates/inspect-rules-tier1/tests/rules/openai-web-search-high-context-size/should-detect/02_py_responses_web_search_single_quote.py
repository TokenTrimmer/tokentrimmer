from openai import OpenAI

client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    store=False,
    prompt_cache_key="search-v2",
    max_tool_calls=5,
    tools=[{'type': 'web_search', 'search_context_size': 'high'}],
    input="Find release notes.",
)
