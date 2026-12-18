from openai import AsyncOpenAI

client = AsyncOpenAI()


async def classify_support_ticket(ticket: str):
    return await client.chat.completions.create(
        model="gpt-5.4",
        messages=[
            {
                "role": "system",
                "content": (
                    "You are a senior customer support triage specialist responsible for "
                    "routing incoming enterprise tickets into billing, security, incident, "
                    "onboarding, or general inquiries. Always verify account tier, SLA "
                    "response window, region compliance requirements, and escalation path "
                    "before choosing a queue. Never invent order IDs or refund amounts. "
                    "Return a concise JSON object containing queue, severity, owner_team, "
                    "and a short justification grounded strictly in the ticket body."
                ),
            },
            {"role": "user", "content": ticket},
        ],
    )
