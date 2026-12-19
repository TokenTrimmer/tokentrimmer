from google import genai
from google.genai import types

client = genai.Client()

def create_cache(doc: str, cache_ttl: str):
    return client.caches.create(
        model="gemini-2.5-pro",
        config=types.CreateCachedContentConfig(
            contents=[doc],
            ttl=cache_ttl,
        ),
    )
