from openai import OpenAI

client = OpenAI()
def handle(org_id: str):
    return client.responses.create(
        model="gpt-5.4",
        prompt_cache_key=f"timestamp-parser-{org_id}",
        input="hi",
    )
