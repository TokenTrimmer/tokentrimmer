from google import genai

client = genai.Client()


def ask(prompt_text: str):
    return client.models.generate_content(
        model="gemini-3.5-flash",
        contents=prompt_text,
    )
