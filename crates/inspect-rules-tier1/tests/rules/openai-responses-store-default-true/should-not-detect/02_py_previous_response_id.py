from openai import OpenAI

client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    previous_response_id="resp_abc123",
    input="Continue the thread.",
)
