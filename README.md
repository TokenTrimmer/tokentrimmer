# TokenTrimmer

> The cost layer for LLM applications. See, plan, and optimize every token across OpenAI, Anthropic, Google, Mistral, Groq, Together, OpenRouter, and local runtimes (Ollama / vLLM / LM Studio).

[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![Status: alpha](https://img.shields.io/badge/status-alpha-yellow.svg)](#status)

TokenTrimmer is four products that ship together:

- **Gateway** — [OpenAI-compatible](COMPATIBILITY.md) HTTP proxy with rule-based routing, two-layer caching (L1 Redis exact-match + L2 pgvector semantic), cross-provider failover with circuit breakers, and per-request cost telemetry via `x-tokentrimmer-*` response headers.
- **Inspect** — Static analyzer that scans Python, TypeScript, and JavaScript codebases for token-waste patterns (30 Tier-1 rules, 12 AST-safe `--fix` autofixers + opt-in `--default-max-tokens`, HTML/SVG/Shields badge/SARIF reports, and native `.pre-commit-hooks.yaml` hooks).
- **Plan** — Deterministic replay simulator that projects how a proposed config change would have affected cost, savings, and cache hit rate, with bootstrap confidence intervals.
- **Reporting** — Dashboard, weekly digest, monthly PDF (closed-source, hosted-only).

This repo is the **open-source core** (Apache 2.0): the Gateway, the `tt` CLI, the Inspect and Plan engines, an MCP server, a retrieval/context-compression engine, an Ed25519-signed audit ledger, and Python/TypeScript/Rust SDKs. The closed-source hosted product lives in a separate repo.

> **New here?** Start with **[`GETTING_STARTED.md`](GETTING_STARTED.md)** — quickstarts plus a copy-paste example for every surface (gateway, inspect, plan, init, mcp, proxy, retrieval, SDKs).

## Status

Alpha. The open-source core is implemented and tested: the Gateway (routing, L1/L2 caching, failover), all 30 Tier-1 Inspect rules (with 12 deterministic AST-safe autofixers), the Plan replay engine, the full `tt` CLI, the MCP server, retrieval, and the three SDKs all ship from this repo, gated by CI (fmt, clippy `-D warnings`, tests, and a self-inspect run).

Two things to know up front, so you don't find out the hard way:

- **Rust crates are on crates.io; Python/npm packages are not yet.** The older `tt-cli` 0.1.0 release lacks the session wrapper and budget flags (use the pinned build below), and the Rust SDK is published as [`tokentrimmer-client`](https://crates.io/crates/tokentrimmer-client) (the code still imports as `tt_client`; the crates.io name `tt-client` belongs to an unrelated project). The Python and TypeScript SDKs are not on PyPI/npm yet — install those from git.
- **OpenAI compatibility is endpoint-scoped, not blanket.** "Point your OpenAI SDK at TokenTrimmer" works fully for chat completions, embeddings, and models. For Responses API (partial), audio, images, and other endpoints, see the [compatibility matrix](COMPATIBILITY.md) for exactly what is and isn't supported.
- **The hosted gateway is not live.** Self-hosting is the supported path today.

## Quick start (self-host)

The Docker image is built from [`Dockerfile`](Dockerfile) and pushed to GHCR on every merge to `main`. The image's entrypoint is `tt`, default command `gateway` (binds `:8080`). Configuration is env-only; Postgres and Redis are optional — without them the Gateway runs in a degraded dev mode (no persistence, no caching).

```bash
# Without DATABASE_URL this is an unauthenticated BYO-key passthrough: each
# caller supplies their own provider key as the Bearer token, and the two
# opt-in vars below acknowledge the public unauthenticated bind. Operator env
# keys (OPENAI_API_KEY, …) are only served with a DB-backed credential store
# AND TT_ALLOW_ENV_CREDENTIAL_FALLBACK=1 — see GETTING_STARTED.md.
docker run -p 8080:8080 \
  -e TT_BIND_ADDR=0.0.0.0 -e TT_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1 \
  ghcr.io/tokentrimmer/tt-cli:latest

# Then point your existing OpenAI SDK at it — one line:
#   base_url="http://localhost:8080/v1"
```

Or install the `tt` binary directly:

```bash
cargo install --locked --git https://github.com/TokenTrimmer/tokentrimmer --rev ffb7738ef3e86a7852c0f2de303e700fd89c5d52 tt-cli
export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
tt --version && tt proxy run --help

# Scan a codebase for token waste
tt inspect ./my-project --fail-on=high

# Standalone `tt-inspect` is a separate install. Start with read-only checks.
cargo install --locked --git https://github.com/TokenTrimmer/tokentrimmer --rev ffb7738ef3e86a7852c0f2de303e700fd89c5d52 tt-inspect-cli
tt-inspect ./my-project --format markdown --fail-on none
tt-inspect ./my-project --fix-dry-run --fail-on none
# Optional, after reviewing the diff: tt-inspect ./my-project --fix
tt-inspect ./my-project --format html > audit.html   # self-contained dark HTML audit report
tt-inspect ./my-project --format badge > badge.json  # Shields.io Endpoint Schema JSON
tt-inspect ./my-project --format svg > badge.svg     # inline SVG status badge
tt-inspect ./my-project --fix-dry-run --format sarif > results.sarif  # SARIF 2.1.0 with artifactChanges
tt-inspect init --pre-commit                   # scaffold budgets, GitHub Action, and .pre-commit-config.yaml
```

For native [pre-commit](https://pre-commit.com/) integration, this repo ships a root [`.pre-commit-hooks.yaml`](.pre-commit-hooks.yaml) (`tt-inspect` and manual `tt-inspect-fix` hooks).

### Local development

```bash
# Toolchain: rust-toolchain.toml pins 1.88.0 and rustup auto-installs it on
# the first cargo command — no manual install needed.

make dev          # optional services for end-to-end testing:
                  # Postgres+pgvector, Redis, MinIO, mailpit
cargo test --workspace
```

## The `tt` CLI

One binary, every surface:

| Command | What it does |
|---|---|
| `tt gateway` | Run the Gateway proxy server |
| `tt inspect` | Scan a codebase for token-waste patterns; also `--cost-diff` and `--suggest-plan` modes |
| `tt plan` | Replay telemetry against a proposed config; project cost/savings with bootstrap CIs |
| `tt audit verify` | Verify the integrity of a hash-chained, Ed25519-signed audit log export |
| `tt chat` | Interactive chat through a gateway — streaming, savings display, optional tool-calling |
| `tt agent run` | Drive a gateway's server-side agent loop (`POST /v1/agent/runs`) over a prompt; prints turns + aggregate cost |
| `tt harness` | Run the cost-governed coding-agent harness over a local repo (ranked context, sandboxed tool broker, optional Fusion multi-model synthesis) |
| `tt ci-comment` | Generate a GitHub PR cost-&-waste audit comment from the local diff + Tier-1 findings (local-only) |
| `tt code` | Run a policy-bound local coding agent through a pinned official vendor SDK runner, emitting patch/cost evidence |
| `tt batch` | Async Batch Lane: submit JSONL files, list / get / cancel batches, download results |
| `tt capabilities` | Print a gateway's runtime capabilities (evidence-backed) |
| `tt proxy` | Local OpenAI/Anthropic-compatible proxy for coding agents (port 31415) |
| `tt advise` | AI cost advisor: scans a repo and recommends optimizations (read-only) |
| `tt route` | Manage routing rules on a gateway (list / show / add / rm) |
| `tt recipes` | Browse / apply per-builder integration recipes (n8n, LangChain, …) |
| `tt workflow` | Offline workflow validate / estimate / cost-diff tools |
| `tt models` | List a gateway's model catalog (context windows, capabilities, pricing) |
| `tt embed` | Embeddings through a gateway, with a cost summary |
| `tt docprep` | Distill a local document/image to text client-side (Document Lane; byte-for-byte parity with the gateway sidecar) |
| `tt verify-receipt` | Verify an Ed25519-signed savings receipt (VCR / savings-bundle) offline |
| `tt retrieval` | RAG doc-add / search (EXPERIMENTAL, in-process — not persisted) |
| `tt context` | Build a ranked, token-budgeted repo context pack for a task (local; powers the MCP tool) |
| `tt connect` | Exchange an invite / connect code for gateway credentials |
| `tt init` | Install TokenTrimmer best-practices config into a repo |
| `tt mcp` | Run the MCP server (stdio or SSE transport) |
| `tt login` / `logout` / `whoami` | Manage the locally stored API key |

## Repo layout

```
crates/
├── shared/                    Provider trait, wire types, errors
├── core/                      Gateway: Axum app, routing, failover, middleware
├── cache/                     L1 (Redis exact-match) + L2 (pgvector semantic)
├── routing/                   Rule engine
├── auth/                      API key validation
├── telemetry/                 OTel + hash-chained, Ed25519-signed audit log
├── config/                    Env config loader
├── tokenize/                  Shared token estimator
├── preview/                   Cost-preview engine
├── inspect-core/              Rule trait, tree-sitter harness
├── inspect-rules-tier1/       The 30 Tier-1 rules
├── plan-core/                 Replay engine + bootstrap CIs
├── retrieval/                 RAG / context-compression engine
├── mcp/                       MCP server
├── client/                    Rust SDK (typed gateway client; on crates.io as `tokentrimmer-client`, imports as `tt_client`)
├── cli/                       `tt` binary
├── ts-types/                  Rust → schema → TS proof-contract generator + drift gate
└── providers/
    ├── openai/                The canonical adapter
    ├── anthropic/             Worked reference (separate system field, cache_control)
    ├── gemini/                Native API (systemInstruction, streamGenerateContent)
    ├── compat/                Shared machinery for OpenAI-wire-compatible providers
    ├── mistral/               OpenAI-compatible
    ├── groq/                  OpenAI-compatible
    ├── together/              OpenAI-compatible
    ├── openrouter/            OpenAI-compatible passthrough
    └── local/                 Ollama / vLLM / LM Studio
sdk-python/                    Python SDK (drop-in openai.OpenAI subclass)
sdk-typescript/                TypeScript SDK
n8n-nodes-tokentrimmer/        n8n community node (TokenTrimmer Chat + credential)
examples/                      Runnable Python + TypeScript snippets
docs/                          Architecture spec + per-surface design and usage docs
```

## Architecture

Read [`docs/tokentrimmer-architecture-spec-v1.md`](docs/tokentrimmer-architecture-spec-v1.md) for the full system design. The numbered docs cover the Inspect rule catalog, the provider adapter contract, the Plan replay design, the cost-preview API, and the Gateway API reference; the `docs/tt-*-usage.md` guides cover `init`, `mcp`, `proxy`, and `retrieval`. The gateway-touching CLI commands (`chat`, `advise`, `route`, `recipes`, `models`, `embed`, `login`) are documented in [`docs/tt-cli-commands.md`](docs/tt-cli-commands.md), and the routing rule model — conditions, actions, and how a route is chosen — in [`docs/routing-rules-guide.md`](docs/routing-rules-guide.md); per-builder integration recipes (n8n, LangChain, LangGraph, Dify) live in [`docs/integrations.md`](docs/integrations.md).

## Contributing

See [`CONTRIBUTING.md`](CONTRIBUTING.md). The repo is engineered to pass its own Inspect rules — see [`AGENTS.md`](AGENTS.md) for the developer playbook and [`.claude/`](.claude/) for the autonomous-build harness.

## Security

Report security issues to `security@tokentrimmer.com`. See [`SECURITY.md`](SECURITY.md).

## License

Apache License 2.0. See [`LICENSE`](LICENSE).
