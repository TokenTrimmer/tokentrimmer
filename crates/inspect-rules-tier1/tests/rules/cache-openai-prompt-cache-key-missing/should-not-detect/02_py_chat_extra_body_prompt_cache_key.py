from openai import OpenAI

client = OpenAI()


def triage_legacy_sdk(user_text: str, tools: list):
    return client.chat.completions.create(
        model="gpt-5.4",
        tools=tools,
        extra_body={"prompt_cache_key": "support-triage-v1"},
        messages=[{"role": "user", "content": user_text}],
    )
