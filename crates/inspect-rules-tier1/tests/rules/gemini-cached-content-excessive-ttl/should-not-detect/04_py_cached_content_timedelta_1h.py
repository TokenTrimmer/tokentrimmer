import datetime
from google.generativeai import caching

cache = caching.CachedContent.create(
    model="models/gemini-2.5-pro",
    contents=["doc"],
    ttl=datetime.timedelta(hours=1),
)
