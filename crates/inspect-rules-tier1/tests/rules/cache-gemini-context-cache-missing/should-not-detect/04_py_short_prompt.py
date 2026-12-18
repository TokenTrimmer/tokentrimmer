import google.generativeai as genai

model = genai.GenerativeModel("gemini-3.5-flash")
resp = model.generate_content("What is the capital of France?")
