from openai import OpenAI

client = OpenAI()


def triage(user_text: str, tools: list):
    return client.chat.completions.create(
        model="gpt-5.4",
        tools=tools,
        prompt_cache_key="support-triage-v1",
        messages=[{"role": "user", "content": user_text}],
    )
