from openai import OpenAI

client = OpenAI()

TOOLS = [
    {
        "type": "function",
        "function": {
            "name": "lookup_order",
            "description": "Look up customer order status by ID.",
            "parameters": {"type": "object", "properties": {"order_id": {"type": "string"}}},
        },
    }
]


def triage(user_text: str):
    return client.chat.completions.create(
        model="gpt-5.4",
        tools=TOOLS,
        messages=[{"role": "user", "content": user_text}],
    )
