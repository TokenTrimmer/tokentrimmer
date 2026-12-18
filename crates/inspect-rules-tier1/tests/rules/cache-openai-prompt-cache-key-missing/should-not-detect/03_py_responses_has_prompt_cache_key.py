from openai import OpenAI

client = OpenAI()


def answer_docs(question: str):
    return client.responses.create(
        model="gpt-5.4",
        prompt_cache_key="docs-qa-v1",
        instructions="""You are a documentation assistant for an API gateway platform.
Answer every question strictly using verified product behavior and cite the exact
HTTP header, CLI subcommand, or configuration key involved. Keep answers concise,
structured, and directly reproducible with runnable commands and citations.""",
        input=question,
    )
