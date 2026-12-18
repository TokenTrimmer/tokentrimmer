import anthropic

client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=512,
    tools=[
        {
            "name": "search_docs",
            "description": "Search docs for answers if the user asks a question about set() or dict.values()",
            "input_schema": {"type": "object", "properties": {}},
        }
    ],
    messages=[{"role": "user", "content": "Help"}],
)
