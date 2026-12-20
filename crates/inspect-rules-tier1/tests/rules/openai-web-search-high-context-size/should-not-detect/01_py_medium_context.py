from openai import OpenAI

client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    store=False,
    max_tool_calls=5,
    tools=[{"type": "web_search_preview", "search_context_size": "medium"}],
    input="News",
)
