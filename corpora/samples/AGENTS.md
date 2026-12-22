# Agent guide (corpus sample)

A short, representative agent-config file so the corpus looks like a real repo.

## Models
- Default: `gpt-6.2-sol` for reasoning, `gpt-6-luna` for chat and lightweight classification.
- Always set an explicit output limit.

## Caching
- Cache long Anthropic system prompts and tool schemas with `cache_control`.

## Agent loops
- Bound every loop with `max_iterations` and keep a sliding history window.
