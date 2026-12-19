from openai import OpenAI

client = OpenAI()
def handle(tenant_id: str):
    return client.responses.create(
        model="gpt-5.4",
        prompt_cache_key=f"support-{tenant_id}-v1",
        input="hi",
    )
