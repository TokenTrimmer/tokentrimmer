from google import genai
from google.genai import types

client = genai.Client()
client.models.generate_content(
    model="gemini-2.5-pro",
    contents="hi",
    config=types.GenerateContentConfig(
        thinking_config=types.ThinkingConfig(thinking_budget=8192),
    ),
)
