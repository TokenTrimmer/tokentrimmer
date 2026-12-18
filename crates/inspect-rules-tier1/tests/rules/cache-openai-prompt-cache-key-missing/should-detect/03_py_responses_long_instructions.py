from openai import OpenAI

client = OpenAI()


def answer_docs(question: str):
    return client.responses.create(
        model="gpt-5.4",
        instructions="""You are a documentation assistant for an API gateway platform.
Answer every question strictly using verified product behavior and cite the exact
HTTP header, CLI subcommand, or configuration key involved. When a caller asks
about billing, clarify the difference between gateway L1/L2 cache hits and
provider-side automatic prompt caching. Keep answers structured, concise, and
reproducible with runnable curl or CLI commands.""",
        input=question,
    )
