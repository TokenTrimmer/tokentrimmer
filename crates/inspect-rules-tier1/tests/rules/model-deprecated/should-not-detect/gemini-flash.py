import google.generativeai as genai

client = genai.GenerativeModel("gemini-3.6-flash")
response = client.generate_content("Hello")
