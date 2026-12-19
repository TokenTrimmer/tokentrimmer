from google import genai
from google.genai import types

client = genai.Client()
cache = client.caches.create(
    model="gemini-2.5-pro",
    config=types.CreateCachedContentConfig(
        contents=["doc"],
        expire_time="2026-12-19T12:00:00Z",
    ),
)
