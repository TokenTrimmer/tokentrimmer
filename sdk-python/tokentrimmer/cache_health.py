"""Prompt-cache health extraction, thrash warnings, and deterministic tool-schema
canonicalization for the TokenTrimmer Python SDK.

Header contract (``crates/core/src/routes/chat.rs``):
- ``x-tokentrimmer-provider-cache-read-tokens``
- ``x-tokentrimmer-provider-cache-write-tokens``
- ``x-tokentrimmer-provider-cache-status`` (``hit`` | ``hit-and-write`` | ``write`` | ``thrash``)
- ``x-tokentrimmer-provider-cache-saved-usd``

Streaming SSE ``tokentrimmer.usage`` contract (``crates/core/src/routes/sse.rs``):
- ``provider_cache_read_tokens``
- ``provider_cache_write_tokens``
- ``provider_cache_status``
- ``provider_cache_saved_usd``
"""

from __future__ import annotations

import json
import logging
import math
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from typing import Any, Literal, Optional, Union

import httpx

ProviderCacheStatus = Literal["hit", "hit-and-write", "write", "thrash"]

_HEADER_CACHE_READ_TOKENS = "x-tokentrimmer-provider-cache-read-tokens"
_HEADER_CACHE_WRITE_TOKENS = "x-tokentrimmer-provider-cache-write-tokens"
_HEADER_CACHE_STATUS = "x-tokentrimmer-provider-cache-status"
_HEADER_CACHE_SAVED_USD = "x-tokentrimmer-provider-cache-saved-usd"

_DEFAULT_MIN_WRITE_TOKENS = 4096
_DEFAULT_LOGGER = logging.getLogger("tokentrimmer.cache_health")

_DEFAULT_REMEDIATION = (
    "Stabilize the prompt prefix: canonicalize tool schemas with canonicalize_tools(), "
    "remove volatile values (timestamps, UUIDs, request IDs) from system prompts, "
    "or run `tt-inspect --fix` to detect and fix cache-busting patterns."
)


@dataclass(frozen=True)
class ProviderCacheHealth:
    """Structured provider prompt-cache health view extracted from headers or a stream."""

    read_tokens: Optional[int]
    write_tokens: Optional[int]
    status: Optional[ProviderCacheStatus]
    saved_usd: Optional[float]
    hit_ratio: Optional[float]
    is_thrashing: bool


@dataclass(frozen=True)
class CacheThrashWarning:
    """Actionable warning emitted when prompt-cache thrashing or a large cold write occurs."""

    status: ProviderCacheStatus
    read_tokens: int
    write_tokens: int
    hit_ratio: Optional[float]
    message: str
    remediation: str


def classify_provider_cache_status(
    read_tokens: int, write_tokens: int
) -> Optional[ProviderCacheStatus]:
    """Deterministic prompt-cache status classification matching Gateway semantics.

    Matches ``crates/core/src/routes/chat.rs::classify_provider_cache_status``:

    - ``(0, 0) -> None``
    - ``(r > 0, 0) -> "hit"``
    - ``(0, w > 0) -> "write"``
    - ``(r >= w) -> "hit-and-write"``
    - ``(r < w) -> "thrash"``

    Rejects booleans, non-integers, and negative counts by returning ``None``.
    """
    if (
        isinstance(read_tokens, bool)
        or isinstance(write_tokens, bool)
        or not isinstance(read_tokens, int)
        or not isinstance(write_tokens, int)
        or read_tokens < 0
        or write_tokens < 0
    ):
        return None
    if read_tokens == 0 and write_tokens == 0:
        return None
    if read_tokens > 0 and write_tokens == 0:
        return "hit"
    if read_tokens == 0 and write_tokens > 0:
        return "write"
    if read_tokens >= write_tokens:
        return "hit-and-write"
    return "thrash"


def _parse_non_neg_int(value: Any) -> Optional[int]:
    if value is None or isinstance(value, bool):
        return None
    if isinstance(value, int):
        return value if value >= 0 else None
    if isinstance(value, str):
        trimmed = value.strip()
        if not trimmed or not trimmed.isascii() or not trimmed.isdigit():
            return None
        return int(trimmed)
    return None


def _parse_non_neg_float(value: Any) -> Optional[float]:
    if value is None or isinstance(value, bool):
        return None
    if isinstance(value, (int, float)):
        parsed = float(value)
        return parsed if math.isfinite(parsed) and parsed >= 0.0 else None
    if isinstance(value, str):
        trimmed = value.strip()
        if not trimmed:
            return None
        try:
            parsed = float(trimmed)
        except ValueError:
            return None
        return parsed if math.isfinite(parsed) and parsed >= 0.0 else None
    return None


def _parse_status(value: Any) -> Optional[ProviderCacheStatus]:
    if not isinstance(value, str):
        return None
    normalized = value.strip().lower()
    if normalized == "hit":
        return "hit"
    if normalized == "hit-and-write":
        return "hit-and-write"
    if normalized == "write":
        return "write"
    if normalized == "thrash":
        return "thrash"
    return None


def _build_health(
    read_tokens: Optional[int],
    write_tokens: Optional[int],
    raw_status: Any,
    saved_usd: Optional[float],
) -> ProviderCacheHealth:
    parsed_status = _parse_status(raw_status)
    has_token_counts = read_tokens is not None or write_tokens is not None
    status = (
        parsed_status
        if parsed_status is not None
        else (
            classify_provider_cache_status(read_tokens or 0, write_tokens or 0)
            if has_token_counts
            else None
        )
    )
    effective_read = read_tokens or 0
    effective_write = write_tokens or 0
    total = effective_read + effective_write
    hit_ratio = (effective_read / total) if (has_token_counts and total > 0) else None
    return ProviderCacheHealth(
        read_tokens=read_tokens,
        write_tokens=write_tokens,
        status=status,
        saved_usd=saved_usd,
        hit_ratio=hit_ratio,
        is_thrashing=(status == "thrash"),
    )


def _normalize_headers(
    headers: Union[httpx.Headers, Mapping[str, Any], Sequence[tuple[str, Any]], None],
) -> Mapping[str, Any]:
    if headers is None:
        return {}
    if isinstance(headers, httpx.Headers):
        return headers
    lowered: dict[str, Any] = {}
    if isinstance(headers, Mapping):
        for key, value in headers.items():
            if isinstance(key, str):
                lowered[key.lower()] = value
        return lowered
    if isinstance(headers, Sequence) and not isinstance(headers, (str, bytes)):
        for entry in headers:
            if isinstance(entry, (tuple, list)) and len(entry) >= 2 and isinstance(entry[0], str):
                lowered[entry[0].lower()] = entry[1]
        return lowered
    return {}


def extract_provider_cache_health(
    headers: Union[httpx.Headers, Mapping[str, str], Sequence[tuple[str, str]]],
) -> ProviderCacheHealth:
    """Extract :class:`ProviderCacheHealth` from response headers.

    Accepts ``httpx.Headers``, a plain mapping (case-insensitive), or a sequence
    of ``(name, value)`` pairs. Falls back to
    :func:`classify_provider_cache_status` when read/write token counts exist
    and the status header is absent or unrecognized.
    """
    normalized = _normalize_headers(headers)
    read_tokens = _parse_non_neg_int(normalized.get(_HEADER_CACHE_READ_TOKENS))
    write_tokens = _parse_non_neg_int(normalized.get(_HEADER_CACHE_WRITE_TOKENS))
    raw_status = normalized.get(_HEADER_CACHE_STATUS)
    saved_usd = _parse_non_neg_float(normalized.get(_HEADER_CACHE_SAVED_USD))
    return _build_health(read_tokens, write_tokens, raw_status, saved_usd)


def _read_attr_or_key(obj: Any, key: str) -> Any:
    if isinstance(obj, Mapping):
        return obj.get(key)
    return getattr(obj, key, None)


def provider_cache_health_from_stream(cost: Any) -> ProviderCacheHealth:
    """Extract :class:`ProviderCacheHealth` from a :class:`StreamCost`,
    :class:`TokenTrimmerMeta`, or raw ``tokentrimmer.usage`` payload dict.
    """
    if cost is None:
        return ProviderCacheHealth(
            read_tokens=None,
            write_tokens=None,
            status=None,
            saved_usd=None,
            hit_ratio=None,
            is_thrashing=False,
        )
    read_tokens = _parse_non_neg_int(_read_attr_or_key(cost, "provider_cache_read_tokens"))
    write_tokens = _parse_non_neg_int(_read_attr_or_key(cost, "provider_cache_write_tokens"))
    raw_status = _read_attr_or_key(cost, "provider_cache_status")
    saved_usd = _parse_non_neg_float(_read_attr_or_key(cost, "provider_cache_saved_usd"))
    return _build_health(read_tokens, write_tokens, raw_status, saved_usd)


def warn_on_cache_thrash(
    health: ProviderCacheHealth,
    *,
    logger: Optional[logging.Logger] = None,
    on_warning: Optional[Callable[[CacheThrashWarning], None]] = None,
    context: Optional[str] = None,
    warn_on_cold_write: bool = False,
    min_write_tokens: int = _DEFAULT_MIN_WRITE_TOKENS,
) -> Optional[CacheThrashWarning]:
    """Emit an actionable warning when prompt-cache thrashing is detected (or
    when ``warn_on_cold_write=True`` and a cold write meets ``min_write_tokens``).

    Returns ``None`` without logging or invoking ``on_warning`` when cache
    health is healthy or unmeasured.
    """
    effective_min_write = (
        min_write_tokens
        if (
            not isinstance(min_write_tokens, bool)
            and isinstance(min_write_tokens, int)
            and min_write_tokens >= 0
        )
        else _DEFAULT_MIN_WRITE_TOKENS
    )

    is_cold_write = (
        warn_on_cold_write
        and health.status == "write"
        and (health.write_tokens or 0) >= effective_min_write
    )
    if not health.is_thrashing and not is_cold_write:
        return None

    status: ProviderCacheStatus = health.status or "thrash"
    read_tokens = health.read_tokens or 0
    write_tokens = health.write_tokens or 0
    hit_ratio = health.hit_ratio

    prefix = f"[TokenTrimmer:{context}]" if context else "[TokenTrimmer]"
    ratio_text = f" (hit ratio {hit_ratio * 100:.1f}%)" if hit_ratio is not None else ""
    if status == "thrash":
        headline = (
            f"Prompt cache thrashing detected: wrote {write_tokens} tokens "
            f"vs read {read_tokens} tokens{ratio_text}."
        )
    else:
        headline = (
            f"Large cold prompt cache write detected: wrote {write_tokens} tokens "
            f"(read {read_tokens} tokens){ratio_text}."
        )

    remediation = _DEFAULT_REMEDIATION
    message = f"{prefix} {headline} {remediation}"
    warning = CacheThrashWarning(
        status=status,
        read_tokens=read_tokens,
        write_tokens=write_tokens,
        hit_ratio=hit_ratio,
        message=message,
        remediation=remediation,
    )

    if on_warning is not None:
        on_warning(warning)
        if logger is not None:
            logger.warning("%s", warning.message)
    else:
        (logger or _DEFAULT_LOGGER).warning("%s", warning.message)

    return warning


def _canonicalize_value(value: Any) -> Any:
    if isinstance(value, Mapping):
        return _canonicalize_mapping(value)
    if isinstance(value, (list, tuple)):
        return [_canonicalize_value(item) for item in value]
    return value


def _canonicalize_mapping(mapping: Mapping[str, Any]) -> dict[str, Any]:
    return {
        key: _canonicalize_value(val)
        for key, val in sorted(mapping.items(), key=lambda kv: str(kv[0]))
    }


def _extract_tool_name(tool: Mapping[str, Any]) -> Optional[str]:
    name = tool.get("name")
    if isinstance(name, str) and name:
        return name
    fn = tool.get("function")
    if isinstance(fn, Mapping):
        fn_name = fn.get("name")
        if isinstance(fn_name, str) and fn_name:
            return fn_name
    if isinstance(name, str):
        return name
    return None


def canonicalize_tools(tools: Sequence[Mapping[str, Any]]) -> list[dict[str, Any]]:
    """Pure, lossless, non-mutating deterministic canonicalizer for OpenAI and
    Anthropic tool definition lists.

    - Recursively deep-clones mappings with keys sorted lexicographically by
      Unicode code point, preserving nested list element order (e.g. ``enum``,
      ``required``) and ``None`` values.
    - Stably sorts the top-level tool list by extracted tool name
      (``tool["name"]`` or ``tool["function"]["name"]``), breaking ties
      deterministically by canonical compact JSON serialization.
    - Never mutates the caller's list or nested mappings.
    """
    decorated: list[tuple[tuple[int, str, str], dict[str, Any]]] = []
    for tool in tools:
        canonical = _canonicalize_mapping(tool)
        name = _extract_tool_name(canonical)
        serialized = json.dumps(
            canonical,
            sort_keys=True,
            separators=(",", ":"),
            ensure_ascii=False,
            default=str,
        )
        sort_key = (0 if name is not None else 1, name if name is not None else "", serialized)
        decorated.append((sort_key, canonical))

    decorated.sort(key=lambda item: item[0])
    return [item[1] for item in decorated]
