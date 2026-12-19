from google import genai

client = genai.Client()

def create_cache(**cache_kwargs):
    return client.caches.create(
        model="gemini-2.5-pro",
        **cache_kwargs,
    )
