from datetime import datetime
from openai import OpenAI

client = OpenAI()
client.chat.completions.create(
    model="gpt-5.4",
    prompt_cache_key=f"support-{datetime.now().isoformat()}",
    messages=[{"role": "user", "content": "hi"}],
)
