from google import genai

client = genai.Client()

def create_cache(cache_config):
    return client.caches.create(
        model="gemini-2.5-pro",
        config=cache_config,
    )
