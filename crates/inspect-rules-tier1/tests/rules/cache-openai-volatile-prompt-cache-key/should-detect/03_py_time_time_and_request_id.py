import time
from openai import OpenAI

client = OpenAI()
def handle(request_id: str):
    return client.chat.completions.create(
        model="gpt-5.4",
        prompt_cache_key=f"req-{request_id}-{time.time()}",
        messages=[{"role": "user", "content": "hi"}],
    )
