"""TokenTrimmer client implementation.

Wraps the official ``openai.OpenAI`` client. Override points:

- Default ``base_url`` points at the hosted Gateway.
- ``chat.completions.create`` is wrapped to:
  - inject the caller's explicit ``default_max_tokens`` (constructor option)
    when the caller supplies no ``max_tokens`` / ``max_completion_tokens`` /
    ``max_output_tokens``. When no default is configured, no cap is injected
    — the request reaches the Gateway exactly as the caller wrote it;
  - lift ``tt_tag`` / ``tt_cost_limit`` / ``tt_cache`` keyword arguments into
    the matching ``X-TokenTrimmer-*`` request headers;
  - attach parsed ``X-TokenTrimmer-*`` response headers to the result as
    ``.tt`` (a :class:`TokenTrimmerMeta`).
- ``gateway`` provides bounded, runtime-validated catalog, capability, and
  request-preflight operations.

Metadata is read from the per-call raw response via the OpenAI SDK's
``with_raw_response`` accessor, so there is no shared mutable state and the
``.tt`` attribution is correct under threads and retries.

Streaming (``stream=True``) returns the SDK ``Stream`` with two TokenTrimmer
adaptations. The Gateway appends a terminal ``event: tokentrimmer.usage`` SSE
frame (cost JSON) after the OpenAI chunk stream; the underlying OpenAI SSE
parser doesn't expect it and turns it into a malformed ``ChatCompletionChunk``
(``choices=None``) that crashes naive iteration. We (a) STRIP that frame before
the OpenAI parser sees it, so chunk iteration is clean, and (b) SURFACE its cost
payload on ``stream.tt`` (a :class:`StreamCost`) once the stream is drained —
mirroring the non-streaming ``.tt`` accessor. ``stream.tt`` is ``None`` until
the terminal frame has been consumed (and stays ``None`` if the Gateway emits
no usage frame, e.g. self-hosted without pricing).
"""

from __future__ import annotations

import json
import math
import os
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from typing import Any, Iterator, Optional, Union

import httpx
from openai import OpenAI

from tokentrimmer.agent import Agent
from tokentrimmer.cache_health import (
    CacheThrashWarning,
    ProviderCacheHealth,
    ProviderCacheStatus,
    canonicalize_tools as _canonicalize_tools_fn,
    extract_provider_cache_health,
    provider_cache_health_from_stream,
    warn_on_cache_thrash as _warn_on_cache_thrash_fn,
)
from tokentrimmer.gateway_metadata import GatewayMetadata

# Internals dependency: the streaming strip below imports `ServerSentEvent` and
# swaps the stream's injectable `_decoder` (built via `client._make_sse_decoder()`).
# These require openai>=1.70.0 (the tested floor pinned in pyproject.toml); on
# older releases the strip silently no-ops and re-exposes the malformed-chunk crash.
from openai._streaming import ServerSentEvent

DEFAULT_BASE_URL = "https://api.tokentrimmer.com/v1"

# The SSE event name the Gateway uses for its terminal cost/usage frame
# (crates/core/src/routes/sse.rs::usage_event; docs/04-gateway-api-reference.md).
_USAGE_EVENT = "tokentrimmer.usage"

# Valid X-TokenTrimmer-Cache REQUEST-override values (API reference §6.1).
# Distinct from the response cache-status values (hit-l1/hit-l2/neg-hit/...).
_VALID_CACHE_OVERRIDES = frozenset({"bypass", "force-write", "read-only", "disabled"})


@dataclass(frozen=True)
class TokenTrimmerMeta:
    """Per-response TokenTrimmer metadata, parsed from response headers.

    Every field is ``None`` when the Gateway didn't populate the corresponding
    header (e.g., self-hosted deployments without telemetry, or pre-1.0
    Gateway versions).
    """

    trace_id: Optional[str]
    provider: Optional[str]
    model_used: Optional[str]
    cost_usd: Optional[float]
    baseline_cost_usd: Optional[float]
    saved_usd: Optional[float]
    cache: Optional[str]  # "hit-l1" | "hit-l2" | "neg-hit" | "miss" | "none" | "sandbox"
    route: Optional[str] = None  # matched route name (x-tokentrimmer-route-matched)
    provider_cache_saved_usd: Optional[float] = None
    provider_cache_read_tokens: Optional[int] = None
    provider_cache_write_tokens: Optional[int] = None
    provider_cache_status: Optional[ProviderCacheStatus] = None

    @property
    def provider_cache(self) -> ProviderCacheHealth:
        """Structured provider prompt-cache health view for this response."""
        return provider_cache_health_from_stream(self)

    @classmethod
    def from_headers(
        cls, headers: Union[httpx.Headers, Mapping[str, str]]
    ) -> "TokenTrimmerMeta":
        """Parse a mapping of response headers into a :class:`TokenTrimmerMeta`.

        The public, reusable entry point to the canonical ``X-TokenTrimmer-*``
        header parser. Accepts an ``httpx.Headers`` (as produced on the SDK's own
        request path) or any plain mapping of header name → value — e.g. the
        ``dict`` a framework integration recovers from a captured HTTP response
        (see :mod:`tokentrimmer.integrations.langchain`). A plain mapping is
        normalised through ``httpx.Headers`` first so lookups stay
        case-insensitive regardless of how the caller cased the keys.
        """
        if not isinstance(headers, httpx.Headers):
            headers = httpx.Headers(dict(headers))
        return _parse_meta(headers)


def _parse_meta(headers: httpx.Headers) -> TokenTrimmerMeta:
    """Read X-TokenTrimmer-* headers off an httpx response, parsing floats."""

    def f(name: str) -> Optional[float]:
        v = headers.get(name)
        if v is None:
            return None
        try:
            return float(v)
        except ValueError:
            return None

    cache_health = extract_provider_cache_health(headers)
    return TokenTrimmerMeta(
        trace_id=headers.get("x-tokentrimmer-trace-id"),
        provider=headers.get("x-tokentrimmer-provider"),
        model_used=headers.get("x-tokentrimmer-model-used"),
        cost_usd=f("x-tokentrimmer-cost-usd"),
        baseline_cost_usd=f("x-tokentrimmer-baseline-cost-usd"),
        saved_usd=f("x-tokentrimmer-saved-usd"),
        cache=headers.get("x-tokentrimmer-cache"),
        # The matched route name rides on `x-tokentrimmer-route-matched` (the
        # gateway stamps it via `stamp_route_matched_header`); surfacing it here
        # lets the OTel semconv mapping populate `tokentrimmer.route`.
        route=headers.get("x-tokentrimmer-route-matched"),
        provider_cache_saved_usd=cache_health.saved_usd,
        provider_cache_read_tokens=cache_health.read_tokens,
        provider_cache_write_tokens=cache_health.write_tokens,
        provider_cache_status=cache_health.status,
    )


@dataclass(frozen=True)
class StreamCost:
    """Cost/usage from the Gateway's terminal ``tokentrimmer.usage`` SSE frame.

    Surfaced on a streaming response as ``stream.tt`` once the stream has been
    drained. This is the streaming counterpart to :class:`TokenTrimmerMeta`
    (which is parsed from response headers on the non-streaming path); the
    streaming cost can't ride on headers because it isn't known until the whole
    response has been generated. Field shape mirrors the Gateway frame
    (crates/core/src/routes/sse.rs::usage_event).
    """

    cost_usd: float
    baseline_cost_usd: float
    saved_usd: float
    provider_cache_saved_usd: float
    input_tokens: int
    output_tokens: int
    cached_tokens: int
    provider_cache_read_tokens: Optional[int] = None
    provider_cache_write_tokens: Optional[int] = None
    provider_cache_status: Optional[ProviderCacheStatus] = None

    @property
    def provider_cache(self) -> ProviderCacheHealth:
        """Structured provider prompt-cache health view for this stream."""
        return provider_cache_health_from_stream(self)

    @classmethod
    def _from_payload(cls, data: dict[str, Any]) -> "StreamCost":
        cache_health = provider_cache_health_from_stream(data)
        return cls(
            cost_usd=float(data.get("cost_usd", 0.0)),
            baseline_cost_usd=float(data.get("baseline_cost_usd", 0.0)),
            saved_usd=float(data.get("saved_usd", 0.0)),
            provider_cache_saved_usd=float(data.get("provider_cache_saved_usd", 0.0)),
            input_tokens=int(data.get("input_tokens", 0)),
            output_tokens=int(data.get("output_tokens", 0)),
            cached_tokens=int(data.get("cached_tokens", 0)),
            provider_cache_read_tokens=cache_health.read_tokens,
            provider_cache_write_tokens=cache_health.write_tokens,
            provider_cache_status=cache_health.status,
        )


class _UsageStrippingDecoder:
    """Wraps the OpenAI SSE decoder to remove the ``tokentrimmer.usage`` frame.

    The OpenAI ``Stream``/``AsyncStream`` drive iteration through an injected SSE
    decoder (``client._make_sse_decoder()``). We swap in this wrapper so the
    Gateway's terminal cost frame never reaches the OpenAI chunk parser (which
    would otherwise emit a malformed chunk). When we see the frame we parse its
    payload into a :class:`StreamCost` and write it onto ``stream.tt`` so the
    caller can read the cost after draining the stream.

    Implements both ``iter_bytes`` (sync ``Stream``) and ``aiter_bytes`` (async
    ``AsyncStream``); the ``SSEBytesDecoder`` protocol declares both.
    """

    def __init__(
        self,
        inner: Any,
        stream: Any,
        on_usage: Optional[Callable[[StreamCost], None]] = None,
    ) -> None:
        self._inner = inner
        self._stream = stream
        self._on_usage = on_usage

    def _intercept(self, sse: ServerSentEvent) -> bool:
        """Return True if the event is the usage frame (and should be dropped)."""
        if sse.event != _USAGE_EVENT:
            return False
        cost: Optional[StreamCost] = None
        try:
            payload = json.loads(sse.data)
            if isinstance(payload, dict):
                cost = StreamCost._from_payload(payload)
        except (ValueError, TypeError):
            # A malformed usage frame is still stripped (never forwarded to the
            # OpenAI parser); we just can't surface cost from it.
            return True
        if cost is not None:
            self._stream.tt = cost
            if self._on_usage is not None:
                self._on_usage(cost)
        return True

    def iter_bytes(self, iterator: Iterator[bytes]) -> Iterator[ServerSentEvent]:
        for sse in self._inner.iter_bytes(iterator):
            if not self._intercept(sse):
                yield sse

    async def aiter_bytes(self, iterator: Any) -> Any:
        async for sse in self._inner.aiter_bytes(iterator):
            if not self._intercept(sse):
                yield sse


def _attach_stream_cost(
    stream: Any,
    on_usage: Optional[Callable[[StreamCost], None]] = None,
) -> Any:
    """Strip the Gateway usage frame from a stream and expose ``stream.tt``.

    Wraps the OpenAI ``Stream``/``AsyncStream``'s SSE decoder so the terminal
    ``tokentrimmer.usage`` frame is dropped before the chunk parser runs, and
    seeds ``stream.tt`` (a :class:`StreamCost`, or ``None`` until the stream is
    drained / if no usage frame was emitted).

    Swapping ``_decoder`` is safe because the OpenAI stream's iterator is a lazy
    generator that reads ``self._decoder`` only when first iterated — which is
    strictly after this returns.
    """
    decoder = getattr(stream, "_decoder", None)
    if decoder is None:
        # Unexpected stream shape (e.g. a future SDK refactor). Don't crash the
        # call; just return it unwrapped (degrades to no .tt, no stripping).
        return stream

    # `tt` is None until the terminal frame is consumed; the decoder writes the
    # parsed StreamCost here when it strips the frame.
    stream.tt = None
    stream._decoder = _UsageStrippingDecoder(decoder, stream, on_usage=on_usage)
    return stream


class TokenTrimmer(OpenAI):
    """OpenAI SDK subclass that routes through TokenTrimmer Gateway.

    All ``openai.OpenAI`` constructor parameters are accepted unchanged.
    ``base_url`` defaults to the hosted gateway; override for self-hosted.

    Batch + Files (``client.files.*`` / ``client.batches.*``) are supported via
    the INHERITED OpenAI surface — the Gateway's ``/v1/files`` + ``/v1/batches``
    endpoints are OpenAI-compatible, so do NOT reimplement them here (that would
    shadow the OpenAI typed resources). See ``tests/test_batch.py``.
    """

    def __init__(
        self,
        api_key: Optional[str] = None,
        base_url: str = DEFAULT_BASE_URL,
        *,
        default_max_tokens: Optional[int] = None,
        warn_on_cache_thrash: Union[bool, Callable[[CacheThrashWarning], None]] = False,
        canonicalize_tools: bool = False,
        **kwargs: Any,
    ) -> None:
        """Initialize the TokenTrimmer client.

        ``default_max_tokens`` is an OPT-IN output cap: when set (and the
        request supplies no explicit ``max_tokens`` / ``max_completion_tokens``
        / ``max_output_tokens``), this value is injected. When ``None`` (the
        default), no cap is injected — the request goes to the Gateway exactly
        as the caller wrote it.

        ``warn_on_cache_thrash`` is OPT-IN: pass ``True`` to emit a warning via
        the ``tokentrimmer.cache_health`` logger whenever non-streaming headers
        or streaming ``tokentrimmer.usage`` frames report cache thrashing, or
        pass a callable ``(CacheThrashWarning) -> None``.

        ``canonicalize_tools`` is OPT-IN: when ``True``, ``chat.completions.create``
        deterministically canonicalizes ``tools`` before sending without
        mutating the caller's list or nested mappings.
        """
        if default_max_tokens is not None and (
            isinstance(default_max_tokens, bool)
            or not isinstance(default_max_tokens, int)
            or default_max_tokens <= 0
        ):
            raise ValueError("default_max_tokens must be a positive integer")
        if isinstance(warn_on_cache_thrash, bool):
            self._warn_on_cache_thrash_enabled = warn_on_cache_thrash
            self._warn_on_cache_thrash_callback: Optional[
                Callable[[CacheThrashWarning], None]
            ] = None
        elif callable(warn_on_cache_thrash):
            self._warn_on_cache_thrash_enabled = True
            self._warn_on_cache_thrash_callback = warn_on_cache_thrash
        else:
            raise TypeError("warn_on_cache_thrash must be a bool or callable")
        self._canonicalize_tools = bool(canonicalize_tools)
        # API-key precedence: explicit `api_key` arg > TOKENTRIMMER_API_KEY env >
        # the base OpenAI SDK's own OPENAI_API_KEY fallback (which kicks in when
        # we pass api_key=None). We only consult TOKENTRIMMER_API_KEY when the
        # caller passed no key, so an explicit argument always wins.
        if api_key is None:
            api_key = os.environ.get("TOKENTRIMMER_API_KEY")
        super().__init__(api_key=api_key, base_url=base_url, **kwargs)
        self._default_max_tokens = default_max_tokens
        self._wrap_chat_completions()
        # Driver for the server-side agent loop (`POST /v1/agent/runs`). Reuses
        # this client's base URL / key / httpx transport. See agent.py.
        self._agent = Agent(self)
        self._gateway = GatewayMetadata(
            str(self.base_url).rstrip("/"),
            str(self.api_key or ""),
        )

    @property
    def agent(self) -> Agent:
        """Driver for the server-side agent loop (``client.agent.run(...)``).

        See :class:`tokentrimmer.agent.Agent`. Mirrors the Rust ``tt-client``
        agent driver: it creates an agent run and, whenever the run pauses on a
        client (non-gateway) tool, executes it via the caller's ``executor`` and
        resumes — until a terminal answer or the resume cap.
        """
        return self._agent

    @property
    def gateway(self) -> GatewayMetadata:
        """Bounded catalog, capability, and request-preflight operations."""
        return self._gateway

    def _wrap_chat_completions(self) -> None:
        completions = self.chat.completions
        original_create = completions.create
        # Capture with_raw_response.create BEFORE patching completions.create,
        # so it references the original underlying method and does not recurse.
        raw_response_create = completions.with_raw_response.create
        # This is also a cached resource whose constructor captures `create`.
        # Materialize it before patching; otherwise its lazy first access wraps
        # our eager parsed-result path and its context manager receives a
        # ChatCompletion instead of an APIResponse (headers/close then fail).
        # Both native raw helpers intentionally retain the OpenAI-only surface.
        _ = completions.with_streaming_response

        def create(*args: Any, **kwargs: Any) -> Any:
            # Explicit opt-in cap: only inject when the caller configured
            # `default_max_tokens` AND supplied no explicit output limit.
            # When `_default_max_tokens` is None (the default), no cap is
            # injected — the request goes to the Gateway as-is.
            if (
                self._default_max_tokens is not None
                and not any(
                    k in kwargs
                    for k in ("max_tokens", "max_completion_tokens", "max_output_tokens")
                )
            ):
                kwargs["max_tokens"] = self._default_max_tokens

            if self._canonicalize_tools and "tools" in kwargs:
                tools_arg = kwargs["tools"]
                if (
                    isinstance(tools_arg, Sequence)
                    and not isinstance(tools_arg, (str, bytes))
                    and len(tools_arg) > 0
                ):
                    kwargs["tools"] = _canonicalize_tools_fn(tools_arg)

            extra_headers = dict(kwargs.pop("extra_headers", {}) or {})
            tt_tag = kwargs.pop("tt_tag", None)
            if tt_tag is not None:
                extra_headers["X-TokenTrimmer-Tag"] = str(tt_tag)
            tt_cost_limit = kwargs.pop("tt_cost_limit", None)
            if tt_cost_limit is not None:
                limit = float(tt_cost_limit)
                if not math.isfinite(limit) or limit <= 0:
                    raise ValueError(
                        f"tt_cost_limit must be a positive finite number; got {tt_cost_limit!r}"
                    )
                extra_headers["X-TokenTrimmer-Cost-Limit-Usd"] = str(limit)
            tt_cache = kwargs.pop("tt_cache", None)
            if tt_cache is not None:
                if tt_cache not in _VALID_CACHE_OVERRIDES:
                    raise ValueError(
                        f"tt_cache must be one of {sorted(_VALID_CACHE_OVERRIDES)}; "
                        f"got {tt_cache!r}"
                    )
                extra_headers["X-TokenTrimmer-Cache"] = tt_cache
            # Streaming: opt into the Gateway's terminal `tokentrimmer.usage`
            # SSE frame via `X-TokenTrimmer-Stream-Usage: 1` (off by default for
            # stock OpenAI SDK compatibility). Strip it before the OpenAI parser
            # sees it and surface its cost on `stream.tt` (None until drained).
            if kwargs.get("stream"):
                if not any(
                    k.lower() == "x-tokentrimmer-stream-usage" for k in extra_headers
                ):
                    extra_headers["X-TokenTrimmer-Stream-Usage"] = "1"
                kwargs["extra_headers"] = extra_headers
                stream = original_create(*args, **kwargs)
                on_usage: Optional[Callable[[StreamCost], None]] = None
                if self._warn_on_cache_thrash_enabled:

                    def _on_stream_usage(cost: StreamCost) -> None:
                        _warn_on_cache_thrash_fn(
                            cost.provider_cache,
                            on_warning=self._warn_on_cache_thrash_callback,
                        )

                    on_usage = _on_stream_usage
                return _attach_stream_cost(stream, on_usage=on_usage)

            if extra_headers:
                kwargs["extra_headers"] = extra_headers

            # Non-streaming: read the per-call raw response so we can parse the
            # X-TokenTrimmer-* headers without any shared mutable state.
            raw = raw_response_create(*args, **kwargs)
            result = raw.parse()
            meta = _parse_meta(raw.headers)
            if self._warn_on_cache_thrash_enabled:
                _warn_on_cache_thrash_fn(
                    meta.provider_cache,
                    on_warning=self._warn_on_cache_thrash_callback,
                )
            try:
                object.__setattr__(result, "tt", meta)
            except Exception:
                setattr(result, "tt", meta)
            return result

        # Monkey-patch the bound method to add the tt_* lifts + .tt metadata.
        self.chat.completions.create = create  # type: ignore[method-assign]
