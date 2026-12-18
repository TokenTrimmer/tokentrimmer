from google import genai
from google.genai import types

client = genai.Client()
resp = client.models.generate_content(
    model="gemini-3.5-flash",
    contents="Summarize in one line.",
    config=types.GenerateContentConfig(system_instruction="Be concise."),
)
