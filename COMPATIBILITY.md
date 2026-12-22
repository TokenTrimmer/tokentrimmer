# TokenTrimmer Compatibility Matrix

This document maps TokenTrimmer's API surface, provider support, and SDK
availability. Check this before assuming an OpenAI-SDK integration is
drop-in compatible — "change the base URL" covers the tested endpoints
below, not the entire OpenAI API.

## API endpoint compatibility

| OpenAI endpoint | TokenTrimmer | Notes |
|---|---|---|
| `POST /v1/chat/completions` | ✅ Full | Buffered + streaming. Extra `X-TokenTrimmer-*` response headers. |
| `GET /v1/models` | ✅ Full | Includes TokenTrimmer extension object (provider, pricing, capabilities). |
| `POST /v1/embeddings` | ✅ Full | Multi-provider routing supported. |
| `POST /v1/messages` | ✅ Full | Anthropic-native Messages ingress (chat pipeline reuse). |
| `POST /v1/responses` | ⚠️ Partial | Stateless bridge: buffered JSON or streaming SSE. See [validation and translation](crates/core/src/routes/responses.rs) for the exact gaps. |
| `POST /v1/files` | ✅ Full | OpenAI-compatible file upload for Batch API. |
| `POST /v1/batches` | ✅ Full | OpenAI-compatible async Batch API with per-model catalog rates. |
| `GET /v1/batches/:id` | ✅ Full | Status, completion, and cancel. |
| Other OpenAI endpoints | ❌ Not implemented | Audio, images, moderations, fine-tuning, assistants, threads. |

## Provider support

| Provider | Adapter | Chat | Streaming | Embeddings | Notes |
|---|---|---|---|---|---|
| OpenAI | `tt-provider-openai` | ✅ | ✅ | ✅ | Supported operations above, not the entire SDK. Includes Flex service tier + Batch API rates. |
| Anthropic | `tt-provider-anthropic` | ✅ | ✅ | ❌ | Native Messages API. Prompt caching (cache_read + cache_write rates). |
| Google Gemini | `tt-provider-gemini` | ✅ | ✅ | ✅ | Gemini 2.0/2.5 series. |
| Mistral | `tt-provider-mistral` | ✅ | ✅ | ✅ | Mistral Large/Medium/Small. |
| Groq | `tt-provider-groq` | ✅ | ✅ | ✅ | Llama/Mixtral families. Low latency. |
| Together | `tt-provider-together` | ✅ | ✅ | ❌ | OpenAI-compatible endpoint. |
| OpenRouter | `tt-provider-openrouter` | ✅ | ✅ | ✅ | Multi-model aggregator passthrough. |
| Azure OpenAI | `tt-provider-azure` | ✅ | ✅ | ✅ | Azure-specific authentication. |
| Local | `tt-provider-local` | ✅ | ✅ | ✅ | Ollama-compatible. Zero catalog rates do not include hardware or hosting. |

## SDK availability

| Language | Package | Status | Installation |
|---|---|---|---|
| Rust | `tokentrimmer-client` | ✅ Published (crates.io) | `cargo add tokentrimmer-client` |
| Python | `tokentrimmer` | ❌ Not on PyPI (in development) | [Source install](GETTING_STARTED.md) or `python -m pip install ./sdk-python` from a reviewed checkout |
| TypeScript | `@tokentrimmer/client` | ❌ Not on npm (in development) | [Build from a clone](sdk-typescript/README.md), then install the local package and its OpenAI peer in the consuming project. |

## "Change the base URL" scope

Use your self-hosted gateway URL (including `/v1`) and its own key. Hosted
access is not assumed. Start with one operation in a test environment:

- `/v1/chat/completions` (buffered + streaming)
- `/v1/models`
- `/v1/embeddings`

It does **not** automatically work for:
- Responses API (partial — stateless requests only; see preflight below)
- Audio, images, or moderation endpoints (not implemented)
- Assistants, threads, or fine-tuning (not implemented)

If your integration uses these endpoints, route them directly to your
provider's API and use TokenTrimmer for the supported paths.

## Preflight before changing a production client

1. Inventory endpoint, stream mode, tools and state per call. Run
   `tt capabilities --help` before querying an authorized test gateway. Its response
   describes that process, not every replica or a model's readiness. If the
   endpoint is not listed, keep it direct. A local agent proxy is a different surface.
2. For `/v1/responses`, use `store: false` with all required input on the
   request. Keep calls requiring `previous_response_id`, conversation state,
   background jobs, nonempty `include` or unsupported tool types direct.
3. Exercise a synthetic request on your test gateway. Confirm auth, error
   handling, JSON or SSE framing and tool argument shapes without executing
   side effects. Sandbox output does not prove provider behavior or quality.
4. Before a real call, approve the data destination, cost limit, comparison
   group and rollback. Keep the original URL and credentials available to
   switch back. Do not automatically replay an ambiguous write or tool call.

## Known limitations

- **Streaming Responses**: the stateless bridge translates supported chat
  deltas to Responses events. Test the exact SDK, model and tool combination.
- **Stateful Responses**: provider-hosted state is not carried across calls.
- **Realtime API**: Not implemented.
- **Audio/Transcription**: Not implemented.
- **Cross-provider routing**: Route targets must share the source
  request's provider for the response to be understood correctly. The
  gateway's cross-provider routing is intentionally limited while pricing
  parity is established.
