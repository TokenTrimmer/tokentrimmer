import datetime
from google.generativeai import caching

def create_legacy_cache(doc: str):
    return caching.CachedContent.create(
        model="models/gemini-2.5-pro",
        contents=[doc],
        ttl=datetime.timedelta(hours=24),
    )
