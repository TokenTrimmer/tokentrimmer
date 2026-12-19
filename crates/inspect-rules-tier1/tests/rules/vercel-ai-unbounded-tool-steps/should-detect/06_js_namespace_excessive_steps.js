import * as ai from 'ai';
import { openai } from '@ai-sdk/openai';

export async function run(prompt, tools) {
  return ai.streamText({
    model: openai('gpt-5.4'),
    tools,
    maxSteps: 100,
    prompt,
  });
}
