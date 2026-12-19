from google import genai
from google.genai import types

client = genai.Client()

def create_cache(doc: str):
    return client.caches.create(
        model="gemini-2.5-pro",
        config=types.CreateCachedContentConfig(
            contents=[doc],
            system_instruction="You are a legal analyst.",
        ),
    )
