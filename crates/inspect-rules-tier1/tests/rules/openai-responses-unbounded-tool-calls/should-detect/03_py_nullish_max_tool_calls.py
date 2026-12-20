from openai import OpenAI

client = OpenAI()

def analyze(prompt: str):
    return client.responses.create(
        model="gpt-5.4",
        store=False,
        prompt_cache_key="analyze-v1",
        tools=[{"type": "function", "name": "lookup", "parameters": {"type": "object"}}],
        max_tool_calls=None,
        input=prompt,
    )
