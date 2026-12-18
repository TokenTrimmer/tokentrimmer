from openai import OpenAI

client = OpenAI()


def summarize_user_only():
    return client.chat.completions.create(
        model="gpt-5.4",
        messages=[
            {
                "role": "user",
                "content": (
                    "Here is a long one-off user pasted email thread without any system "
                    "message, developer instructions, or tool definitions. It is well over "
                    "six hundred characters long solely because the user pasted a large "
                    "document directly into the user turn rather than sending a reusable "
                    "static prefix that could be shared across concurrent requests. "
                    "Please summarize the main action items in three bullet points and "
                    "highlight any unresolved scheduling conflicts mentioned in the thread."
                ),
            }
        ],
    )
