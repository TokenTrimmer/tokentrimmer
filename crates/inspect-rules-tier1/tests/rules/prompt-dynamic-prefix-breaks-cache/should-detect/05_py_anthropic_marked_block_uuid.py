import uuid
import anthropic

client = anthropic.Anthropic()


def ask(question: str, handbook: str):
    return client.messages.create(
        model="claude-sonnet-4-6",
        max_tokens=512,
        system=[
            {
                "type": "text",
                "text": f"Request {uuid.uuid4()}. Follow the handbook. {handbook}",
                "cache_control": {"type": "ephemeral"},
            }
        ],
        messages=[{"role": "user", "content": question}],
    )
