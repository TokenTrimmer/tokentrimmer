from openai import OpenAI

client = OpenAI()

def research(query: str):
    return client.responses.create(
        model="gpt-5.4",
        store=False,
        prompt_cache_key="research-v1",
        tools=[{"type": "web_search_preview"}],
        input=query,
    )
