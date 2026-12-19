import uuid
from openai import OpenAI

client = OpenAI()
trace_id = str(uuid.uuid4())
client.responses.create(model="gpt-5.4", input="hi")
