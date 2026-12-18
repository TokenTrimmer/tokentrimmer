import OpenAI from "openai";

const client = new OpenAI();

export async function followUp(prevId: string, msg: string) {
  return client.responses.create({
    model: "gpt-5.4",
    previous_response_id: prevId,
    input: msg,
  });
}
