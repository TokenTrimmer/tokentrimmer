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

import hashlib
import inspect
import json
import logging
import math
import re
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from typing import Any, Literal, Optional, TypeVar, Union, cast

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
    """Pure, lossless, non-mutating deterministic canonicalizer for OpenAI,
    Anthropic, and Gemini tool definition lists.

    - Recursively deep-clones mappings with keys sorted lexicographically by
      Unicode code point, preserving nested list element order (e.g. ``enum``,
      ``required``) and ``None`` values.
    - Canonicalizes nested Gemini ``functionDeclarations`` and
      ``function_declarations`` arrays deterministically by declaration name.
    - Stably sorts the top-level tool list by extracted tool name
      (``tool["name"]`` or ``tool["function"]["name"]``), breaking ties
      deterministically by canonical compact JSON serialization.
    - Never mutates the caller's list or nested mappings.
    """
    decorated: list[tuple[tuple[int, str, str], dict[str, Any]]] = []
    for tool in tools:
        canonical = _canonicalize_mapping(tool)
        raw_decls = canonical.get("functionDeclarations")
        if _is_non_str_sequence(raw_decls) and all(isinstance(item, Mapping) for item in raw_decls):
            canonical["functionDeclarations"] = canonicalize_tools(raw_decls)
        raw_snake_decls = canonical.get("function_declarations")
        if _is_non_str_sequence(raw_snake_decls) and all(
            isinstance(item, Mapping) for item in raw_snake_decls
        ):
            canonical["function_declarations"] = canonicalize_tools(raw_snake_decls)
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


# --- Standalone zero-lock-in cache-hygiene wrappers -------------------------

AnthropicCacheTtl = Literal["5m", "1h"]
OpenAIPromptCacheRetention = Literal["in_memory", "24h"]
GeminiCacheWarningCode = Literal[
    "volatile_system_instruction",
    "ttl_defaulted",
    "ttl_clamped_max_24h",
    "ttl_invalid_defaulted",
]


@dataclass(frozen=True)
class GeminiCacheWarning:
    """Structured warning emitted by :func:`prepare_gemini_cache`."""

    code: GeminiCacheWarningCode
    message: str
    markers: tuple[str, ...] = ()
    original_ttl: Optional[Union[str, int, float]] = None
    applied_ttl: Optional[str] = None


@dataclass(frozen=True)
class PreparedGeminiCache:
    """Structured result returned by :func:`prepare_gemini_cache`."""

    payload: dict[str, Any]
    warnings: list[GeminiCacheWarning]
    volatile_markers: list[str]
    cached_content: Optional[dict[str, Any]]

_ClientT = TypeVar("_ClientT")

_MAX_ANTHROPIC_CACHE_BREAKPOINTS = 4

_VOLATILE_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    (
        "iso_date",
        re.compile(r"(?:^|\D)20\d{2}-(?:0[1-9]|1[0-2])-(?:0[1-9]|[12]\d|3[01])(?:\D|$)"),
    ),
    (
        "uuid",
        re.compile(
            r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b",
            re.IGNORECASE,
        ),
    ),
    ("current_time", re.compile(r"\bcurrent_time\b", re.IGNORECASE)),
    ("request_id", re.compile(r"\brequest_id\b", re.IGNORECASE)),
    ("session_id", re.compile(r"\bsession_id\b", re.IGNORECASE)),
)

_NON_PREFIX_CHARS_RE = re.compile(r"[^a-z0-9_-]+")


def _is_non_str_sequence(value: Any) -> bool:
    return isinstance(value, Sequence) and not isinstance(value, (str, bytes, bytearray))


def _make_cache_control(ttl: AnthropicCacheTtl) -> dict[str, Any]:
    if ttl == "1h":
        return {"type": "ephemeral", "ttl": "1h"}
    return {"type": "ephemeral"}


def _has_cache_control(item: Any) -> bool:
    return isinstance(item, Mapping) and isinstance(item.get("cache_control"), Mapping)


def _detect_volatile_system_markers(system: Any) -> list[str]:
    text = ""
    if isinstance(system, str):
        text = system
    elif _is_non_str_sequence(system):
        parts = [
            block["text"]
            for block in system
            if isinstance(block, Mapping) and isinstance(block.get("text"), str)
        ]
        text = "\n".join(parts)
    if not text:
        return []
    return [marker for marker, pattern in _VOLATILE_PATTERNS if pattern.search(text)]


def _collect_anthropic_breakpoints(out: dict[str, Any]) -> list[tuple[Any, ...]]:
    bps: list[tuple[Any, ...]] = []
    tools = out.get("tools")
    if _is_non_str_sequence(tools):
        for i, tool in enumerate(tools):
            if isinstance(tool, Mapping) and isinstance(tool.get("cache_control"), Mapping):
                bps.append(("tools", i, tool["cache_control"]))
    system = out.get("system")
    if _is_non_str_sequence(system):
        for i, block in enumerate(system):
            if isinstance(block, Mapping) and isinstance(block.get("cache_control"), Mapping):
                bps.append(("system", i, block["cache_control"]))
    messages = out.get("messages")
    if _is_non_str_sequence(messages):
        for mi, msg in enumerate(messages):
            if not isinstance(msg, Mapping):
                continue
            content = msg.get("content")
            if _is_non_str_sequence(content):
                for bi, block in enumerate(content):
                    if isinstance(block, Mapping) and isinstance(
                        block.get("cache_control"), Mapping
                    ):
                        bps.append(("message_block", mi, bi, block["cache_control"]))
            if isinstance(msg.get("cache_control"), Mapping):
                bps.append(("message", mi, msg["cache_control"]))
    return bps


def _update_anthropic_breakpoint(
    out: dict[str, Any],
    loc: tuple[Any, ...],
    next_cache_control: Optional[dict[str, Any]],
    cloned: dict[str, Any],
) -> None:
    section = loc[0]
    if section == "tools":
        idx: int = loc[1]
        if not cloned["tools"]:
            out["tools"] = list(out["tools"])
            cloned["tools"] = True
        copy = dict(out["tools"][idx])
        if next_cache_control is None:
            copy.pop("cache_control", None)
        else:
            copy["cache_control"] = next_cache_control
        out["tools"][idx] = copy
        return

    if section == "system":
        idx = loc[1]
        if not cloned["system"]:
            out["system"] = list(out["system"])
            cloned["system"] = True
        copy = dict(out["system"][idx])
        if next_cache_control is None:
            copy.pop("cache_control", None)
        else:
            copy["cache_control"] = next_cache_control
        out["system"][idx] = copy
        return

    msg_idx: int = loc[1]
    if not cloned["messages"]:
        out["messages"] = list(out["messages"])
        cloned["messages"] = True
    if msg_idx not in cloned["message_indices"]:
        orig_msg = out["messages"][msg_idx]
        msg_copy = dict(orig_msg)
        if _is_non_str_sequence(orig_msg.get("content")):
            msg_copy["content"] = list(orig_msg["content"])
        out["messages"][msg_idx] = msg_copy
        cloned["message_indices"].add(msg_idx)
    msg = out["messages"][msg_idx]

    if section == "message_block":
        block_idx: int = loc[2]
        block_copy = dict(msg["content"][block_idx])
        if next_cache_control is None:
            block_copy.pop("cache_control", None)
        else:
            block_copy["cache_control"] = next_cache_control
        msg["content"][block_idx] = block_copy
    else:
        if next_cache_control is None:
            msg.pop("cache_control", None)
        else:
            msg["cache_control"] = next_cache_control


_canonicalize_tools_fn = canonicalize_tools
_warn_on_cache_thrash_fn = warn_on_cache_thrash


def prepare_anthropic_cache(
    params: Mapping[str, Any],
    *,
    ttl: AnthropicCacheTtl = "5m",
    canonicalize_tools: bool = True,
    cache_tools: bool = True,
    cache_system: bool = True,
    on_volatile_warning: Optional[Callable[[list[str]], None]] = None,
) -> dict[str, Any]:
    """Pure, non-mutating cache-hygiene preprocessor for Anthropic Messages API
    request parameters.

    - Deterministically canonicalizes ``tools`` (when ``canonicalize_tools=True``)
      while preserving any trailing ``cache_control`` breakpoint on ``tools[-1]``.
    - Places ``cache_control`` (``{"type": "ephemeral"}`` or with ``"ttl": "1h"``)
      on ``tools[-1]`` (when ``tools`` is non-empty and lacks ``cache_control``)
      and on ``system[-1]`` (safely lifting a non-empty plain string ``system``
      into a text block list when ``system`` lacks ``cache_control``).
    - Enforces Anthropic's hard ``<= 4`` ``cache_control`` breakpoint cap
      (keeping the first 2 and last 2 in ``tools -> system -> messages`` order).
    - Enforces Anthropic's monotonic ``1h -> 5m`` TTL ordering (promoting any
      earlier 5m/default breakpoint preceding a ``1h`` breakpoint to ``ttl="1h"``).
    - Optionally checks leading static ``system`` text for volatile markers
      (``iso_date``, ``uuid``, ``current_time``, ``request_id``, ``session_id``).
    - Never mutates the caller's mapping or nested containers.
    """
    effective_ttl: AnthropicCacheTtl = "1h" if ttl == "1h" else "5m"
    out: dict[str, Any] = dict(params)
    cloned: dict[str, Any] = {
        "tools": False,
        "system": False,
        "messages": False,
        "message_indices": set(),
    }

    if on_volatile_warning is not None:
        markers = _detect_volatile_system_markers(params.get("system"))
        if markers:
            on_volatile_warning(markers)

    # 1. Canonicalize tools (preserving any trailing cache_control on tools[-1])
    #    and place cache_control on tools[-1] when tools lack cache_control.
    raw_tools = out.get("tools")
    if _is_non_str_sequence(raw_tools) and len(raw_tools) > 0:
        tools_list: list[Any]
        if canonicalize_tools:
            last_orig = raw_tools[-1]
            trailing_marker: Optional[dict[str, Any]] = None
            to_sort: Sequence[Any] = raw_tools
            if isinstance(last_orig, Mapping) and isinstance(
                last_orig.get("cache_control"), Mapping
            ):
                trailing_marker = _canonicalize_mapping(last_orig["cache_control"])
                stripped_last = dict(last_orig)
                stripped_last.pop("cache_control", None)
                to_sort = [*raw_tools[:-1], stripped_last]
            tools_list = _canonicalize_tools_fn(to_sort)
            if trailing_marker is not None and len(tools_list) > 0:
                last_sorted = tools_list[-1]
                if isinstance(last_sorted, Mapping):
                    tools_list[-1] = {**last_sorted, "cache_control": trailing_marker}
            out["tools"] = tools_list
            cloned["tools"] = True
        else:
            tools_list = list(raw_tools)

        if cache_tools and not any(_has_cache_control(t) for t in tools_list):
            last_tool = tools_list[-1]
            if isinstance(last_tool, Mapping):
                if not cloned["tools"]:
                    out["tools"] = tools_list
                    cloned["tools"] = True
                tools_list[-1] = {**last_tool, "cache_control": _make_cache_control(effective_ttl)}

    # 2. Place cache_control on system[-1], safely lifting non-empty string system.
    if cache_system:
        raw_system = out.get("system")
        if isinstance(raw_system, str) and len(raw_system) > 0:
            out["system"] = [
                {
                    "type": "text",
                    "text": raw_system,
                    "cache_control": _make_cache_control(effective_ttl),
                }
            ]
            cloned["system"] = True
        elif _is_non_str_sequence(raw_system) and len(raw_system) > 0:
            if not any(_has_cache_control(b) for b in raw_system):
                last_block = raw_system[-1]
                if isinstance(last_block, Mapping):
                    next_system = list(raw_system)
                    next_system[-1] = {
                        **last_block,
                        "cache_control": _make_cache_control(effective_ttl),
                    }
                    out["system"] = next_system
                    cloned["system"] = True

    # 3. Enforce Anthropic's <= 4 breakpoint cap (keep first 2 & last 2 in
    #    tools -> system -> messages order).
    breakpoints = _collect_anthropic_breakpoints(out)
    if len(breakpoints) > _MAX_ANTHROPIC_CACHE_BREAKPOINTS:
        for loc in breakpoints[2:-2]:
            _update_anthropic_breakpoint(out, loc, None, cloned)
        breakpoints = [breakpoints[0], breakpoints[1], breakpoints[-2], breakpoints[-1]]

    # 4. Enforce monotonic 1h -> 5m TTL ordering across surviving breakpoints.
    seen_1h = False
    for loc in reversed(breakpoints):
        cc: Mapping[str, Any] = loc[-1]
        if cc.get("ttl") == "1h":
            seen_1h = True
        elif seen_1h:
            promoted = {**cc, "ttl": "1h"}
            _update_anthropic_breakpoint(out, loc, promoted, cloned)

    return out


def _sanitize_cache_key_prefix(raw: str) -> str:
    cleaned = _NON_PREFIX_CHARS_RE.sub("-", raw.strip().lower()).strip("-")[:32]
    return cleaned if cleaned else "default"


def _extract_openai_static_system(src: Mapping[str, Any]) -> list[Any]:
    raw_list = src.get("messages")
    if not _is_non_str_sequence(raw_list):
        raw_list = src.get("input")
        if not _is_non_str_sequence(raw_list):
            return []
    static_prefix: list[Any] = []
    for item in raw_list:
        if not isinstance(item, Mapping):
            break
        raw_role = item.get("role")
        role = raw_role.lower() if isinstance(raw_role, str) else ""
        if role not in ("system", "developer"):
            break
        static_prefix.append(
            _canonicalize_value({"role": role, "content": item.get("content", None)})
        )
    return static_prefix


_OpenAIStreamOptionsPolicy = Literal["auto", "chat", "responses"]


def _prepare_openai_cache_internal(
    params: Mapping[str, Any],
    *,
    namespace: Optional[str] = None,
    retention: Optional[OpenAIPromptCacheRetention] = None,
    canonicalize_tools: bool = True,
    stream_options_policy: _OpenAIStreamOptionsPolicy = "auto",
) -> dict[str, Any]:
    out: dict[str, Any] = dict(params)

    raw_tools = params.get("tools")
    has_tools_seq = _is_non_str_sequence(raw_tools)
    canonical_tools_for_hash = _canonicalize_tools_fn(raw_tools) if has_tools_seq else []
    if has_tools_seq and canonicalize_tools:
        out["tools"] = canonical_tools_for_hash

    existing_key = out.get("prompt_cache_key")
    if not isinstance(existing_key, str) or not existing_key.strip():
        namespace_raw = namespace.strip() if isinstance(namespace, str) else ""
        raw_model = params.get("model")
        model_raw = raw_model.strip() if isinstance(raw_model, str) else ""
        if namespace_raw:
            prefix = _sanitize_cache_key_prefix(namespace_raw)
        elif model_raw:
            prefix = _sanitize_cache_key_prefix(model_raw)
        else:
            prefix = "default"

        raw_instructions = params.get("instructions")
        seed = _canonicalize_value(
            {
                "instructions": raw_instructions if isinstance(raw_instructions, str) else "",
                "model": raw_model if isinstance(raw_model, str) else "",
                "namespace": namespace_raw,
                "system": _extract_openai_static_system(params),
                "tools": canonical_tools_for_hash,
            }
        )
        serialized = json.dumps(
            seed,
            sort_keys=True,
            separators=(",", ":"),
            ensure_ascii=False,
            default=str,
        )
        digest12 = hashlib.sha256(serialized.encode("utf-8")).hexdigest()[:12]
        out["prompt_cache_key"] = f"tt-cache-{prefix}-{digest12}"

    if retention in ("in_memory", "24h"):
        existing_retention = out.get("prompt_cache_retention")
        if not isinstance(existing_retention, str) or not existing_retention.strip():
            out["prompt_cache_retention"] = retention

    is_responses_payload = not _is_non_str_sequence(params.get("messages")) and (
        params.get("input") is not None or params.get("instructions") is not None
    )
    should_inject_stream_usage = params.get("stream") is True and (
        stream_options_policy == "chat"
        or (stream_options_policy == "auto" and not is_responses_payload)
    )
    if should_inject_stream_usage:
        existing_stream_opts = params.get("stream_options")
        if isinstance(existing_stream_opts, Mapping):
            if existing_stream_opts.get("include_usage") is not False:
                out["stream_options"] = {**existing_stream_opts, "include_usage": True}
        elif existing_stream_opts is None:
            out["stream_options"] = {"include_usage": True}

    return out


def prepare_openai_cache(
    params: Mapping[str, Any],
    *,
    namespace: Optional[str] = None,
    retention: Optional[OpenAIPromptCacheRetention] = None,
    canonicalize_tools: bool = True,
) -> dict[str, Any]:
    """Pure, non-mutating cache-hygiene preprocessor for OpenAI Chat Completions
    and Responses API request parameters.

    - Deterministically canonicalizes ``tools`` (when present and
      ``canonicalize_tools=True``).
    - When ``prompt_cache_key`` is absent or blank, derives a deterministic
      stable key ``tt-cache-<prefix>-<sha256_12>`` hashed from the static
      system/developer prompt, Responses ``instructions``, canonicalized tools,
      model, and optional ``namespace`` (byte-for-byte identical to TypeScript's
      ``prepareOpenAICache``).
    - When ``retention`` (``"in_memory"`` | ``"24h"``) is provided and
      ``prompt_cache_retention`` is absent or blank, sets
      ``prompt_cache_retention``.
    - When ``stream=True`` on Chat Completions payloads, automatically sets
      ``stream_options={"include_usage": True}`` (preserving any other
      ``stream_options`` keys and respecting an explicit ``include_usage=False``).
    - Never mutates the caller's mapping or nested containers.
    """
    return _prepare_openai_cache_internal(
        params,
        namespace=namespace,
        retention=retention,
        canonicalize_tools=canonicalize_tools,
        stream_options_policy="auto",
    )


_DEFAULT_GEMINI_CACHE_TTL = "3600s"
_MAX_GEMINI_CACHE_TTL_SECONDS = 86400
_MAX_GEMINI_CACHE_TTL = "86400s"
_GEMINI_TTL_RE = re.compile(r"^(\d+(?:\.\d+)?)\s*(s|m|h|d)?$", re.IGNORECASE)


def _canonicalize_gemini_tools(tools: Sequence[Any]) -> list[Any]:
    if all(isinstance(item, Mapping) for item in tools):
        return _canonicalize_tools_fn(tools)
    out: list[Any] = []
    for item in tools:
        if isinstance(item, Mapping):
            out.extend(_canonicalize_tools_fn([item]))
        else:
            out.append(item)
    return out


def _extract_gemini_instruction_text(node: Any) -> str:
    if isinstance(node, str):
        return node
    if _is_non_str_sequence(node):
        parts: list[str] = []
        for item in node:
            text = _extract_gemini_instruction_text(item)
            if text:
                parts.append(text)
        return "\n".join(parts)
    if _is_non_primitive_obj(node):
        parts = []
        text_val = _read_attr_or_key(node, "text")
        if isinstance(text_val, str) and text_val:
            parts.append(text_val)
        parts_val = _read_attr_or_key(node, "parts")
        if _is_non_str_sequence(parts_val):
            sub = _extract_gemini_instruction_text(parts_val)
            if sub:
                parts.append(sub)
        return "\n".join(parts)
    return ""


def _detect_volatile_gemini_instruction_markers(payload: Mapping[str, Any]) -> list[str]:
    candidates: list[Any] = [
        payload.get("systemInstruction"),
        payload.get("system_instruction"),
    ]
    cfg = payload.get("config")
    if _is_non_primitive_obj(cfg):
        candidates.append(_read_attr_or_key(cfg, "systemInstruction"))
        candidates.append(_read_attr_or_key(cfg, "system_instruction"))
    chunks: list[str] = []
    for cand in candidates:
        text = _extract_gemini_instruction_text(cand)
        if text:
            chunks.append(text)
    combined = "\n".join(chunks)
    if not combined:
        return []
    return [marker for marker, pattern in _VOLATILE_PATTERNS if pattern.search(combined)]


def _parse_gemini_ttl_seconds(raw: Any) -> Optional[float]:
    if isinstance(raw, bool):
        return None
    if isinstance(raw, (int, float)):
        val = float(raw)
        return val if math.isfinite(val) and val > 0.0 else None
    if isinstance(raw, str):
        trimmed = raw.strip()
        match = _GEMINI_TTL_RE.match(trimmed)
        if not match:
            return None
        try:
            value = float(match.group(1))
        except ValueError:
            return None
        if not math.isfinite(value) or value <= 0.0:
            return None
        unit = (match.group(2) or "s").lower()
        mult = 86400.0 if unit == "d" else 3600.0 if unit == "h" else 60.0 if unit == "m" else 1.0
        secs = value * mult
        return secs if math.isfinite(secs) and secs > 0.0 else None
    return None


def _resolve_gemini_cache_ttl(raw_ttl: Any, warnings: list[GeminiCacheWarning]) -> str:
    if raw_ttl is None or (isinstance(raw_ttl, str) and not raw_ttl.strip()):
        warnings.append(
            GeminiCacheWarning(
                code="ttl_defaulted",
                message=(
                    'Gemini CachedContent TTL omitted; defaulted to "3600s" (1h) '
                    "to avoid unbounded cache storage billing."
                ),
                applied_ttl=_DEFAULT_GEMINI_CACHE_TTL,
            )
        )
        return _DEFAULT_GEMINI_CACHE_TTL

    seconds = _parse_gemini_ttl_seconds(raw_ttl)
    if seconds is None:
        orig: Union[str, int, float] = (
            raw_ttl
            if (isinstance(raw_ttl, (str, int, float)) and not isinstance(raw_ttl, bool))
            else str(raw_ttl)
        )
        warnings.append(
            GeminiCacheWarning(
                code="ttl_invalid_defaulted",
                message='Invalid Gemini CachedContent TTL; defaulted to "3600s" (1h).',
                original_ttl=orig,
                applied_ttl=_DEFAULT_GEMINI_CACHE_TTL,
            )
        )
        return _DEFAULT_GEMINI_CACHE_TTL

    rounded = max(1, math.floor(seconds + 0.5))
    if rounded > _MAX_GEMINI_CACHE_TTL_SECONDS:
        orig = (
            raw_ttl
            if (isinstance(raw_ttl, (str, int, float)) and not isinstance(raw_ttl, bool))
            else str(raw_ttl)
        )
        warnings.append(
            GeminiCacheWarning(
                code="ttl_clamped_max_24h",
                message=(
                    'Gemini CachedContent TTL exceeds 24h (86400s); clamped to "86400s" '
                    "to cap storage costs."
                ),
                original_ttl=orig,
                applied_ttl=_MAX_GEMINI_CACHE_TTL,
            )
        )
        return _MAX_GEMINI_CACHE_TTL

    return f"{rounded}s"


def prepare_gemini_cache(
    payload: Mapping[str, Any],
    *,
    canonicalize_tools: bool = True,
    on_volatile_warning: Optional[Callable[[list[str]], None]] = None,
    build_cached_content: Optional[bool] = None,
    ttl: Optional[Union[str, int, float]] = None,
    display_name: Optional[str] = None,
    model: Optional[str] = None,
) -> PreparedGeminiCache:
    """Pure, non-mutating cache-hygiene preprocessor for Google Gemini
    (``google-genai`` SDK and Gemini REST API) payloads.

    - Deterministically canonicalizes ``tools`` / ``functionDeclarations`` /
      ``function_declarations`` (both top-level and inside mapping ``config``)
      with nested keys sorted by Unicode code point (byte-for-byte identical to
      TypeScript's ``prepareGeminiCache``).
    - Detects volatile timestamps/dates, UUIDs, ``current_time``, ``request_id``,
      and ``session_id`` inside ``systemInstruction`` / ``system_instruction``,
      reporting structured ``warnings`` and invoking ``on_volatile_warning``.
    - Optionally builds a safe ``CachedContent`` creation payload
      (``cached_content``) with default ``ttl="3600s"``, emitting structured
      warnings if TTL is omitted or exceeds 24h (clamped to ``"86400s"``).
    - Never mutates the caller's mapping or nested containers.
    """
    out: dict[str, Any] = dict(payload)
    warnings: list[GeminiCacheWarning] = []

    if canonicalize_tools:
        raw_tools = payload.get("tools")
        if _is_non_str_sequence(raw_tools):
            out["tools"] = _canonicalize_gemini_tools(raw_tools)
        raw_decls = payload.get("functionDeclarations")
        if _is_non_str_sequence(raw_decls):
            out["functionDeclarations"] = _canonicalize_gemini_tools(raw_decls)
        raw_snake_decls = payload.get("function_declarations")
        if _is_non_str_sequence(raw_snake_decls):
            out["function_declarations"] = _canonicalize_gemini_tools(raw_snake_decls)

        raw_cfg = payload.get("config")
        if isinstance(raw_cfg, Mapping):
            has_tools = _is_non_str_sequence(raw_cfg.get("tools"))
            has_decls = _is_non_str_sequence(raw_cfg.get("functionDeclarations"))
            has_snake_decls = _is_non_str_sequence(raw_cfg.get("function_declarations"))
            if has_tools or has_decls or has_snake_decls:
                next_cfg = dict(raw_cfg)
                if has_tools:
                    next_cfg["tools"] = _canonicalize_gemini_tools(raw_cfg["tools"])
                if has_decls:
                    next_cfg["functionDeclarations"] = _canonicalize_gemini_tools(
                        raw_cfg["functionDeclarations"]
                    )
                if has_snake_decls:
                    next_cfg["function_declarations"] = _canonicalize_gemini_tools(
                        raw_cfg["function_declarations"]
                    )
                out["config"] = next_cfg

    volatile_markers = _detect_volatile_gemini_instruction_markers(payload)
    if volatile_markers:
        warnings.append(
            GeminiCacheWarning(
                code="volatile_system_instruction",
                message=(
                    f"Volatile markers ({', '.join(volatile_markers)}) detected in Gemini "
                    "systemInstruction; move dynamic values into user contents to preserve "
                    "prompt-cache hits."
                ),
                markers=tuple(volatile_markers),
            )
        )
        if on_volatile_warning is not None:
            on_volatile_warning(list(volatile_markers))

    should_build_cached_content = build_cached_content is True or (
        build_cached_content is None and (ttl is not None or display_name is not None)
    )

    cached_content: Optional[dict[str, Any]] = None
    if should_build_cached_content:
        out_cfg = out.get("config")
        cfg_map = out_cfg if isinstance(out_cfg, Mapping) else None
        raw_ttl = ttl if ttl is not None else payload.get("ttl")
        if raw_ttl is None and cfg_map is not None:
            raw_ttl = cfg_map.get("ttl")
        applied_ttl = _resolve_gemini_cache_ttl(raw_ttl, warnings)

        draft: dict[str, Any] = {"ttl": applied_ttl}

        model_val: Optional[str] = None
        if isinstance(model, str) and model.strip():
            model_val = model
        elif isinstance(payload.get("model"), str) and payload["model"].strip():
            model_val = payload["model"]
        if model_val is not None:
            draft["model"] = model_val

        display_val = (
            display_name
            if isinstance(display_name, str) and display_name.strip()
            else payload.get("displayName")
            if isinstance(payload.get("displayName"), str) and payload["displayName"].strip()
            else payload.get("display_name")
            if isinstance(payload.get("display_name"), str) and payload["display_name"].strip()
            else None
        )
        if display_val is not None:
            draft["displayName"] = display_val

        raw_system = payload.get("systemInstruction")
        if raw_system is None:
            raw_system = payload.get("system_instruction")
        if raw_system is None and cfg_map is not None:
            raw_system = cfg_map.get("systemInstruction")
            if raw_system is None:
                raw_system = cfg_map.get("system_instruction")
        if isinstance(raw_system, str) and raw_system:
            draft["systemInstruction"] = {"parts": [{"text": raw_system}]}
        elif raw_system is not None:
            draft["systemInstruction"] = _canonicalize_value(raw_system)

        resolved_tools: Any = None
        if _is_non_str_sequence(out.get("tools")):
            resolved_tools = out["tools"]
        elif cfg_map is not None and _is_non_str_sequence(cfg_map.get("tools")):
            resolved_tools = cfg_map["tools"]
        elif _is_non_str_sequence(out.get("functionDeclarations")):
            resolved_tools = [{"functionDeclarations": out["functionDeclarations"]}]
        elif _is_non_str_sequence(out.get("function_declarations")):
            resolved_tools = [{"functionDeclarations": out["function_declarations"]}]
        elif cfg_map is not None and _is_non_str_sequence(cfg_map.get("functionDeclarations")):
            resolved_tools = [{"functionDeclarations": cfg_map["functionDeclarations"]}]
        elif cfg_map is not None and _is_non_str_sequence(cfg_map.get("function_declarations")):
            resolved_tools = [{"functionDeclarations": cfg_map["function_declarations"]}]
        if resolved_tools is not None:
            draft["tools"] = (
                _canonicalize_gemini_tools(resolved_tools)
                if canonicalize_tools
                else _canonicalize_value(resolved_tools)
            )

        raw_tool_config = payload.get("toolConfig")
        if raw_tool_config is None:
            raw_tool_config = payload.get("tool_config")
        if raw_tool_config is None and cfg_map is not None:
            raw_tool_config = cfg_map.get("toolConfig")
            if raw_tool_config is None:
                raw_tool_config = cfg_map.get("tool_config")
        if raw_tool_config is not None:
            draft["toolConfig"] = _canonicalize_value(raw_tool_config)

        raw_contents = payload.get("contents")
        if isinstance(raw_contents, str) and raw_contents:
            draft["contents"] = [{"role": "user", "parts": [{"text": raw_contents}]}]
        elif raw_contents is not None:
            draft["contents"] = _canonicalize_value(raw_contents)

        cached_content = _canonicalize_mapping(draft)

    return PreparedGeminiCache(
        payload=out,
        warnings=warnings,
        volatile_markers=volatile_markers,
        cached_content=cached_content,
    )


_EMPTY_CACHE_HEALTH = ProviderCacheHealth(
    read_tokens=None,
    write_tokens=None,
    status=None,
    saved_usd=None,
    hit_ratio=None,
    is_thrashing=False,
)


def _is_non_primitive_obj(value: Any) -> bool:
    return value is not None and not isinstance(value, (str, bytes, bytearray, int, float, bool))


def _first_non_neg_int(*values: Any) -> Optional[int]:
    for val in values:
        parsed = _parse_non_neg_int(val)
        if parsed is not None:
            return parsed
    return None


def extract_provider_cache_health_from_usage(usage: Any) -> ProviderCacheHealth:
    """Extract :class:`ProviderCacheHealth` directly from a native provider
    ``response.usage`` or ``response.usage_metadata`` object or dict (zero
    TokenTrimmer Gateway required).

    Supports:
    - Native Anthropic Messages API (``cache_read_input_tokens``,
      ``cache_creation_input_tokens``, ``cache_creation.{ephemeral_5m_input_tokens,
      ephemeral_1h_input_tokens}``, ``input_tokens``)
    - Native OpenAI Chat Completions (``prompt_tokens_details.cached_tokens``,
      ``prompt_tokens``)
    - Native OpenAI Responses API (``input_tokens_details.cached_tokens``,
      ``input_tokens``)
    - Native Google Gemini (``usage_metadata`` / ``usageMetadata``,
      ``cached_content_token_count`` / ``cachedContentTokenCount``,
      ``prompt_token_count`` / ``promptTokenCount``)

    Returns the exact same :class:`ProviderCacheHealth` shape as
    :func:`extract_provider_cache_health` so :func:`warn_on_cache_thrash` works
    out of the box.
    """
    if not _is_non_primitive_obj(usage):
        return _EMPTY_CACHE_HEALTH

    # 1. Anthropic native usage.
    anthropic_read = _parse_non_neg_int(_read_attr_or_key(usage, "cache_read_input_tokens"))
    anthropic_write = _parse_non_neg_int(_read_attr_or_key(usage, "cache_creation_input_tokens"))
    if anthropic_write is None:
        cc = _read_attr_or_key(usage, "cache_creation")
        if _is_non_primitive_obj(cc):
            w5m = _parse_non_neg_int(_read_attr_or_key(cc, "ephemeral_5m_input_tokens"))
            w1h = _parse_non_neg_int(_read_attr_or_key(cc, "ephemeral_1h_input_tokens"))
            if w5m is not None or w1h is not None:
                anthropic_write = (w5m or 0) + (w1h or 0)
    if anthropic_read is not None or anthropic_write is not None:
        return _build_health(anthropic_read or 0, anthropic_write or 0, None, None)

    # 2. OpenAI Chat Completions (`prompt_tokens_details.cached_tokens`, `prompt_tokens`).
    prompt_details = _read_attr_or_key(usage, "prompt_tokens_details")
    if _is_non_primitive_obj(prompt_details):
        cached = _parse_non_neg_int(_read_attr_or_key(prompt_details, "cached_tokens"))
        if cached is not None:
            prompt_tokens = _parse_non_neg_int(_read_attr_or_key(usage, "prompt_tokens"))
            base = _build_health(cached, 0, None, None)
            if prompt_tokens is not None and prompt_tokens > 0:
                return ProviderCacheHealth(
                    read_tokens=base.read_tokens,
                    write_tokens=base.write_tokens,
                    status=base.status,
                    saved_usd=base.saved_usd,
                    hit_ratio=min(1.0, cached / prompt_tokens),
                    is_thrashing=base.is_thrashing,
                )
            return base

    # 3. OpenAI Responses API (`input_tokens_details.cached_tokens`, `input_tokens`).
    input_details = _read_attr_or_key(usage, "input_tokens_details")
    if _is_non_primitive_obj(input_details):
        cached = _parse_non_neg_int(_read_attr_or_key(input_details, "cached_tokens"))
        if cached is not None:
            input_tokens = _parse_non_neg_int(_read_attr_or_key(usage, "input_tokens"))
            base = _build_health(cached, 0, None, None)
            if input_tokens is not None and input_tokens > 0:
                return ProviderCacheHealth(
                    read_tokens=base.read_tokens,
                    write_tokens=base.write_tokens,
                    status=base.status,
                    saved_usd=base.saved_usd,
                    hit_ratio=min(1.0, cached / input_tokens),
                    is_thrashing=base.is_thrashing,
                )
            return base

    # 4. Google Gemini (`usage_metadata` / `usageMetadata`, both snake_case and camelCase).
    nested_gemini = _read_attr_or_key(usage, "usageMetadata")
    if not _is_non_primitive_obj(nested_gemini):
        nested_gemini = _read_attr_or_key(usage, "usage_metadata")
    gemini_meta = nested_gemini if _is_non_primitive_obj(nested_gemini) else usage
    gemini_cached = _first_non_neg_int(
        _read_attr_or_key(gemini_meta, "cachedContentTokenCount"),
        _read_attr_or_key(gemini_meta, "cached_content_token_count"),
    )
    if gemini_cached is not None:
        gemini_prompt = _first_non_neg_int(
            _read_attr_or_key(gemini_meta, "promptTokenCount"),
            _read_attr_or_key(gemini_meta, "prompt_token_count"),
        )
        base = _build_health(gemini_cached, 0, None, None)
        if gemini_prompt is not None and gemini_prompt > 0:
            return ProviderCacheHealth(
                read_tokens=base.read_tokens,
                write_tokens=base.write_tokens,
                status=base.status,
                saved_usd=base.saved_usd,
                hit_ratio=min(1.0, gemini_cached / gemini_prompt),
                is_thrashing=base.is_thrashing,
            )
        return base

    # 5. Flat `cached_tokens` fallback.
    flat_cached = _parse_non_neg_int(_read_attr_or_key(usage, "cached_tokens"))
    if flat_cached is not None:
        total_prompt = _first_non_neg_int(
            _read_attr_or_key(usage, "prompt_tokens"),
            _read_attr_or_key(usage, "input_tokens"),
        )
        base = _build_health(flat_cached, 0, None, None)
        if total_prompt is not None and total_prompt > 0:
            return ProviderCacheHealth(
                read_tokens=base.read_tokens,
                write_tokens=base.write_tokens,
                status=base.status,
                saved_usd=base.saved_usd,
                hit_ratio=min(1.0, flat_cached / total_prompt),
                is_thrashing=base.is_thrashing,
            )
        return base

    return _EMPTY_CACHE_HEALTH


@dataclass(frozen=True)
class _UsageInspectConfig:
    warn_enabled: bool
    on_warning: Optional[Callable[[CacheThrashWarning], None]]
    on_cache_health: Optional[Callable[[ProviderCacheHealth], None]]
    context: Optional[str]
    warn_on_cold_write: bool
    min_write_tokens: int
    logger: Optional[logging.Logger]


_ProviderStreamMode = Literal["openai", "anthropic", "gemini"]


def _build_inspect_config(
    warn_on_cache_thrash: Union[bool, Callable[[CacheThrashWarning], None]],
    on_cache_health: Optional[Callable[[ProviderCacheHealth], None]],
    context: Optional[str],
    warn_on_cold_write: bool,
    min_write_tokens: int,
    logger: Optional[logging.Logger],
) -> _UsageInspectConfig:
    if isinstance(warn_on_cache_thrash, bool):
        warn_enabled = warn_on_cache_thrash
        on_warning = None
    elif callable(warn_on_cache_thrash):
        warn_enabled = True
        on_warning = warn_on_cache_thrash
    else:
        raise TypeError("warn_on_cache_thrash must be a bool or callable")
    return _UsageInspectConfig(
        warn_enabled=warn_enabled,
        on_warning=on_warning,
        on_cache_health=on_cache_health,
        context=context,
        warn_on_cold_write=warn_on_cold_write,
        min_write_tokens=min_write_tokens,
        logger=logger,
    )


def _emit_cache_health_from_usage(usage: Any, config: _UsageInspectConfig) -> None:
    health = extract_provider_cache_health_from_usage(usage)
    if config.on_cache_health is not None:
        config.on_cache_health(health)
    if config.warn_enabled:
        _warn_on_cache_thrash_fn(
            health,
            logger=config.logger,
            on_warning=config.on_warning,
            context=config.context,
            warn_on_cold_write=config.warn_on_cold_write,
            min_write_tokens=config.min_write_tokens,
        )


def _extract_usage_object_from_response(response: Any, mode: _ProviderStreamMode) -> Any:
    if not _is_non_primitive_obj(response):
        return None
    if mode == "gemini":
        meta = _read_attr_or_key(response, "usage_metadata")
        if _is_non_primitive_obj(meta):
            return meta
        meta = _read_attr_or_key(response, "usageMetadata")
        if _is_non_primitive_obj(meta):
            return meta
        usage = _read_attr_or_key(response, "usage")
        return usage if _is_non_primitive_obj(usage) else None
    usage = _read_attr_or_key(response, "usage")
    return usage if _is_non_primitive_obj(usage) else None


def _inspect_usage_response(
    response: Any,
    config: _UsageInspectConfig,
    mode: _ProviderStreamMode = "openai",
) -> None:
    usage = _extract_usage_object_from_response(response, mode)
    if usage is None:
        return
    _emit_cache_health_from_usage(usage, config)


def _merge_non_neg_field(target: dict[str, Any], key: str, incoming: Any) -> None:
    parsed = _parse_non_neg_int(incoming)
    if parsed is None:
        return
    existing = _parse_non_neg_int(target.get(key))
    if existing is None or parsed > 0 or existing == 0:
        target[key] = parsed


class _StreamCacheHealthObserver:
    def __init__(self, mode: _ProviderStreamMode, config: _UsageInspectConfig) -> None:
        self._mode = mode
        self._config = config
        self._emitted = False
        self._has_usage = False
        self._last_usage: Any = None
        self._anthropic_acc: dict[str, Any] = {}
        self._gemini_acc: dict[str, Any] = {}

    def _merge_anthropic_usage(self, usage: Any) -> None:
        self._has_usage = True
        _merge_non_neg_field(
            self._anthropic_acc, "input_tokens", _read_attr_or_key(usage, "input_tokens")
        )
        _merge_non_neg_field(
            self._anthropic_acc, "output_tokens", _read_attr_or_key(usage, "output_tokens")
        )
        _merge_non_neg_field(
            self._anthropic_acc,
            "cache_read_input_tokens",
            _read_attr_or_key(usage, "cache_read_input_tokens"),
        )
        _merge_non_neg_field(
            self._anthropic_acc,
            "cache_creation_input_tokens",
            _read_attr_or_key(usage, "cache_creation_input_tokens"),
        )
        cc = _read_attr_or_key(usage, "cache_creation")
        if _is_non_primitive_obj(cc):
            existing = self._anthropic_acc.get("cache_creation")
            if not isinstance(existing, dict):
                existing = {}
            _merge_non_neg_field(
                existing,
                "ephemeral_5m_input_tokens",
                _read_attr_or_key(cc, "ephemeral_5m_input_tokens"),
            )
            _merge_non_neg_field(
                existing,
                "ephemeral_1h_input_tokens",
                _read_attr_or_key(cc, "ephemeral_1h_input_tokens"),
            )
            if existing:
                self._anthropic_acc["cache_creation"] = existing

    def _merge_gemini_usage(self, meta: Any) -> None:
        self._has_usage = True
        _merge_non_neg_field(
            self._gemini_acc,
            "promptTokenCount",
            _first_non_neg_int(
                _read_attr_or_key(meta, "promptTokenCount"),
                _read_attr_or_key(meta, "prompt_token_count"),
            ),
        )
        _merge_non_neg_field(
            self._gemini_acc,
            "cachedContentTokenCount",
            _first_non_neg_int(
                _read_attr_or_key(meta, "cachedContentTokenCount"),
                _read_attr_or_key(meta, "cached_content_token_count"),
            ),
        )
        _merge_non_neg_field(
            self._gemini_acc,
            "candidatesTokenCount",
            _first_non_neg_int(
                _read_attr_or_key(meta, "candidatesTokenCount"),
                _read_attr_or_key(meta, "candidates_token_count"),
            ),
        )
        _merge_non_neg_field(
            self._gemini_acc,
            "totalTokenCount",
            _first_non_neg_int(
                _read_attr_or_key(meta, "totalTokenCount"),
                _read_attr_or_key(meta, "total_token_count"),
            ),
        )

    def observe_chunk(self, chunk: Any) -> None:
        if not _is_non_primitive_obj(chunk):
            return

        if self._mode == "openai":
            usage = _read_attr_or_key(chunk, "usage")
            if _is_non_primitive_obj(usage):
                self._last_usage = usage
                self._has_usage = True
                return
            resp = _read_attr_or_key(chunk, "response")
            if _is_non_primitive_obj(resp):
                resp_usage = _read_attr_or_key(resp, "usage")
                if _is_non_primitive_obj(resp_usage):
                    self._last_usage = resp_usage
                    self._has_usage = True
            return

        if self._mode == "anthropic":
            ev_type = _read_attr_or_key(chunk, "type")
            if ev_type == "message_start":
                msg = _read_attr_or_key(chunk, "message")
                if _is_non_primitive_obj(msg):
                    msg_usage = _read_attr_or_key(msg, "usage")
                    if _is_non_primitive_obj(msg_usage):
                        self._merge_anthropic_usage(msg_usage)
                return
            if ev_type == "message_delta":
                delta_usage = _read_attr_or_key(chunk, "usage")
                if _is_non_primitive_obj(delta_usage):
                    self._merge_anthropic_usage(delta_usage)
                return
            msg = _read_attr_or_key(chunk, "message")
            if _is_non_primitive_obj(msg):
                msg_usage = _read_attr_or_key(msg, "usage")
                if _is_non_primitive_obj(msg_usage):
                    self._merge_anthropic_usage(msg_usage)
                    return
            chunk_usage = _read_attr_or_key(chunk, "usage")
            if _is_non_primitive_obj(chunk_usage):
                self._merge_anthropic_usage(chunk_usage)
            return

        # Gemini streaming chunks carry `usage_metadata` or `usageMetadata`.
        meta = _read_attr_or_key(chunk, "usage_metadata")
        if not _is_non_primitive_obj(meta):
            meta = _read_attr_or_key(chunk, "usageMetadata")
        if _is_non_primitive_obj(meta):
            self._merge_gemini_usage(meta)

    def observe_final_message(self, message: Any) -> None:
        if self._emitted:
            return
        usage = _extract_usage_object_from_response(message, self._mode)
        if usage is None:
            return
        self._emitted = True
        _emit_cache_health_from_usage(usage, self._config)

    def finalize(self) -> None:
        if self._emitted or not self._has_usage:
            return
        self._emitted = True
        if self._mode == "anthropic":
            usage: Any = self._anthropic_acc
        elif self._mode == "gemini":
            usage = self._gemini_acc
        else:
            usage = self._last_usage
        if usage is not None:
            _emit_cache_health_from_usage(usage, self._config)


def _is_pydantic_or_non_stream_model(obj: Any) -> bool:
    if isinstance(obj, (Mapping, list, tuple, set, frozenset)):
        return True
    if hasattr(obj, "model_fields") or hasattr(obj, "model_dump"):
        return True
    return False


def _is_stream_like(obj: Any, mode: _ProviderStreamMode, *, expect_stream: bool = False) -> bool:
    if not _is_non_primitive_obj(obj):
        return False
    if isinstance(obj, (Mapping, list, tuple, set, frozenset)):
        return False
    if hasattr(obj, "__aiter__") or hasattr(obj, "__anext__"):
        return True
    if hasattr(obj, "__next__"):
        return True
    if expect_stream:
        return (
            hasattr(obj, "__iter__")
            or hasattr(obj, "__enter__")
            or hasattr(obj, "__aenter__")
            or (
                mode == "anthropic"
                and (hasattr(obj, "get_final_message") or hasattr(obj, "final_message"))
            )
        )
    if _is_pydantic_or_non_stream_model(obj):
        return False
    if _extract_usage_object_from_response(obj, mode) is not None:
        return False
    if hasattr(obj, "__iter__"):
        return True
    if mode == "anthropic" and (hasattr(obj, "get_final_message") or hasattr(obj, "final_message")):
        return True
    return False


def _wrap_text_stream(
    text_stream: Any,
    parent_target: Any,
    observer: _StreamCacheHealthObserver,
) -> Any:
    if hasattr(text_stream, "__aiter__"):

        async def _async_gen() -> Any:
            errored = False
            try:
                async for item in text_stream:
                    yield item
            except BaseException:
                errored = True
                raise
            finally:
                if not errored:
                    observer.observe_final_message(
                        getattr(parent_target, "current_message_snapshot", None)
                    )

        return _async_gen()

    if hasattr(text_stream, "__iter__"):

        def _sync_gen() -> Any:
            errored = False
            try:
                for item in text_stream:
                    yield item
            except BaseException:
                errored = True
                raise
            finally:
                if not errored:
                    observer.observe_final_message(
                        getattr(parent_target, "current_message_snapshot", None)
                    )

        return _sync_gen()

    return text_stream


class _ObservedStreamBase:
    """Transparent delegating stream proxy that observes usage without mutating chunks."""

    def __init__(
        self,
        target: Any,
        observer: _StreamCacheHealthObserver,
        mode: _ProviderStreamMode,
    ) -> None:
        object.__setattr__(self, "_target", target)
        object.__setattr__(self, "_observer", observer)
        object.__setattr__(self, "_mode", mode)

    def __getattr__(self, name: str) -> Any:
        target = object.__getattribute__(self, "_target")
        observer = object.__getattribute__(self, "_observer")
        mode = object.__getattribute__(self, "_mode")

        if mode == "anthropic" and name in ("get_final_message", "final_message"):
            orig = getattr(target, name)
            if callable(orig):

                def _wrapped_final(*args: Any, **kwargs: Any) -> Any:
                    res = orig(*args, **kwargs)
                    if inspect.isawaitable(res):

                        async def _await_final(awaitable: Any) -> Any:
                            msg = await awaitable
                            observer.observe_final_message(msg)
                            return msg

                        return _await_final(res)
                    observer.observe_final_message(res)
                    return res

                return _wrapped_final

        if mode == "anthropic" and name in ("until_done", "done"):
            orig = getattr(target, name)
            if callable(orig):

                def _wrapped_done(*args: Any, **kwargs: Any) -> Any:
                    res = orig(*args, **kwargs)
                    if inspect.isawaitable(res):

                        async def _await_done(awaitable: Any) -> Any:
                            val = await awaitable
                            observer.observe_final_message(
                                getattr(target, "current_message_snapshot", None)
                            )
                            return val

                        return _await_done(res)
                    observer.observe_final_message(
                        getattr(target, "current_message_snapshot", None)
                    )
                    return res

                return _wrapped_done

        if mode == "anthropic" and name == "text_stream":
            raw_text = getattr(target, "text_stream")
            return _wrap_text_stream(raw_text, target, observer)

        if name == "close":
            orig_close = getattr(target, "close")
            if callable(orig_close):

                def _wrapped_close(*args: Any, **kwargs: Any) -> Any:
                    res = orig_close(*args, **kwargs)
                    if inspect.isawaitable(res):

                        async def _await_close(awaitable: Any) -> Any:
                            val = await awaitable
                            observer.finalize()
                            return val

                        return _await_close(res)
                    observer.finalize()
                    return res

                return _wrapped_close

        return getattr(target, name)

    def __repr__(self) -> str:
        return f"{type(self).__name__}({object.__getattribute__(self, '_target')!r})"


class _SyncObservedStreamProxy(_ObservedStreamBase):
    def __init__(
        self,
        target: Any,
        observer: _StreamCacheHealthObserver,
        mode: _ProviderStreamMode,
    ) -> None:
        super().__init__(target, observer, mode)
        object.__setattr__(self, "_sync_iter", None)
        object.__setattr__(self, "_entered_inner", None)

    def __iter__(self) -> _SyncObservedStreamProxy:
        if object.__getattribute__(self, "_sync_iter") is None:
            object.__setattr__(self, "_sync_iter", iter(object.__getattribute__(self, "_target")))
        return self

    def __next__(self) -> Any:
        sync_iter = object.__getattribute__(self, "_sync_iter")
        if sync_iter is None:
            sync_iter = iter(object.__getattribute__(self, "_target"))
            object.__setattr__(self, "_sync_iter", sync_iter)
        observer = object.__getattribute__(self, "_observer")
        try:
            chunk = next(sync_iter)
        except StopIteration:
            observer.finalize()
            raise
        observer.observe_chunk(chunk)
        return chunk

    def __enter__(self) -> Any:
        target = object.__getattribute__(self, "_target")
        entered = target.__enter__()
        if entered is target:
            return self
        object.__setattr__(self, "_entered_inner", entered)
        return _wrap_stream_with_observer(
            entered,
            object.__getattribute__(self, "_observer"),
            object.__getattribute__(self, "_mode"),
            expect_stream=True,
        )

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> Any:
        target = object.__getattribute__(self, "_target")
        observer = object.__getattribute__(self, "_observer")
        mode = object.__getattribute__(self, "_mode")
        entered = object.__getattribute__(self, "_entered_inner")
        res = target.__exit__(exc_type, exc_val, exc_tb)
        if exc_type is None:
            if mode == "anthropic":
                snap_holder = entered if entered is not None else target
                observer.observe_final_message(
                    getattr(snap_holder, "current_message_snapshot", None)
                )
            observer.finalize()
        return res


class _AsyncObservedStreamProxy(_ObservedStreamBase):
    def __init__(
        self,
        target: Any,
        observer: _StreamCacheHealthObserver,
        mode: _ProviderStreamMode,
    ) -> None:
        super().__init__(target, observer, mode)
        object.__setattr__(self, "_async_iter", None)
        object.__setattr__(self, "_aentered_inner", None)

    def __aiter__(self) -> _AsyncObservedStreamProxy:
        if object.__getattribute__(self, "_async_iter") is None:
            object.__setattr__(
                self, "_async_iter", object.__getattribute__(self, "_target").__aiter__()
            )
        return self

    async def __anext__(self) -> Any:
        async_iter = object.__getattribute__(self, "_async_iter")
        if async_iter is None:
            async_iter = object.__getattribute__(self, "_target").__aiter__()
            object.__setattr__(self, "_async_iter", async_iter)
        observer = object.__getattribute__(self, "_observer")
        try:
            chunk = await async_iter.__anext__()
        except StopAsyncIteration:
            observer.finalize()
            raise
        observer.observe_chunk(chunk)
        return chunk

    async def __aenter__(self) -> Any:
        target = object.__getattribute__(self, "_target")
        entered = await target.__aenter__()
        if entered is target:
            return self
        object.__setattr__(self, "_aentered_inner", entered)
        return _wrap_stream_with_observer(
            entered,
            object.__getattribute__(self, "_observer"),
            object.__getattribute__(self, "_mode"),
            expect_stream=True,
        )

    async def __aexit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> Any:
        target = object.__getattribute__(self, "_target")
        observer = object.__getattribute__(self, "_observer")
        mode = object.__getattribute__(self, "_mode")
        entered = object.__getattribute__(self, "_aentered_inner")
        res = await target.__aexit__(exc_type, exc_val, exc_tb)
        if exc_type is None:
            if mode == "anthropic":
                snap_holder = entered if entered is not None else target
                observer.observe_final_message(
                    getattr(snap_holder, "current_message_snapshot", None)
                )
            observer.finalize()
        return res


class _HybridObservedStreamProxy(_SyncObservedStreamProxy, _AsyncObservedStreamProxy):
    def __init__(
        self,
        target: Any,
        observer: _StreamCacheHealthObserver,
        mode: _ProviderStreamMode,
    ) -> None:
        _ObservedStreamBase.__init__(self, target, observer, mode)
        object.__setattr__(self, "_sync_iter", None)
        object.__setattr__(self, "_entered_inner", None)
        object.__setattr__(self, "_async_iter", None)
        object.__setattr__(self, "_aentered_inner", None)


class _SyncContextObservedProxy(_ObservedStreamBase):
    def __init__(
        self,
        target: Any,
        observer: _StreamCacheHealthObserver,
        mode: _ProviderStreamMode,
    ) -> None:
        super().__init__(target, observer, mode)
        object.__setattr__(self, "_entered_inner", None)

    def __enter__(self) -> Any:
        target = object.__getattribute__(self, "_target")
        entered = target.__enter__()
        object.__setattr__(self, "_entered_inner", entered)
        return _wrap_stream_with_observer(
            entered,
            object.__getattribute__(self, "_observer"),
            object.__getattribute__(self, "_mode"),
            expect_stream=True,
        )

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> Any:
        target = object.__getattribute__(self, "_target")
        observer = object.__getattribute__(self, "_observer")
        mode = object.__getattribute__(self, "_mode")
        entered = object.__getattribute__(self, "_entered_inner")
        res = target.__exit__(exc_type, exc_val, exc_tb)
        if exc_type is None:
            if mode == "anthropic" and entered is not None:
                observer.observe_final_message(getattr(entered, "current_message_snapshot", None))
            observer.finalize()
        return res


class _AsyncContextObservedProxy(_ObservedStreamBase):
    def __init__(
        self,
        target: Any,
        observer: _StreamCacheHealthObserver,
        mode: _ProviderStreamMode,
    ) -> None:
        super().__init__(target, observer, mode)
        object.__setattr__(self, "_aentered_inner", None)

    async def __aenter__(self) -> Any:
        target = object.__getattribute__(self, "_target")
        entered = await target.__aenter__()
        object.__setattr__(self, "_aentered_inner", entered)
        return _wrap_stream_with_observer(
            entered,
            object.__getattribute__(self, "_observer"),
            object.__getattribute__(self, "_mode"),
            expect_stream=True,
        )

    async def __aexit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> Any:
        target = object.__getattribute__(self, "_target")
        observer = object.__getattribute__(self, "_observer")
        mode = object.__getattribute__(self, "_mode")
        entered = object.__getattribute__(self, "_aentered_inner")
        res = await target.__aexit__(exc_type, exc_val, exc_tb)
        if exc_type is None:
            if mode == "anthropic" and entered is not None:
                observer.observe_final_message(getattr(entered, "current_message_snapshot", None))
            observer.finalize()
        return res


def _wrap_stream_with_observer(
    stream: Any,
    observer: _StreamCacheHealthObserver,
    mode: _ProviderStreamMode,
    *,
    expect_stream: bool = False,
) -> Any:
    if not _is_stream_like(stream, mode, expect_stream=expect_stream):
        observer.observe_final_message(stream)
        return stream

    has_sync_iter = hasattr(stream, "__iter__") or hasattr(stream, "__next__")
    has_async_iter = hasattr(stream, "__aiter__") or hasattr(stream, "__anext__")
    if has_sync_iter and has_async_iter:
        return _HybridObservedStreamProxy(stream, observer, mode)
    if has_async_iter:
        return _AsyncObservedStreamProxy(stream, observer, mode)
    if has_sync_iter:
        return _SyncObservedStreamProxy(stream, observer, mode)
    if hasattr(stream, "__aenter__") and hasattr(stream, "__enter__"):
        return _HybridObservedStreamProxy(stream, observer, mode)
    if hasattr(stream, "__aenter__"):
        return _AsyncContextObservedProxy(stream, observer, mode)
    if hasattr(stream, "__enter__"):
        return _SyncContextObservedProxy(stream, observer, mode)
    return _ObservedStreamBase(stream, observer, mode)


def _inspect_or_wrap_response(
    resolved: Any,
    config: _UsageInspectConfig,
    mode: _ProviderStreamMode,
    *,
    expect_stream: bool = False,
) -> Any:
    if _is_stream_like(resolved, mode, expect_stream=expect_stream):
        observer = _StreamCacheHealthObserver(mode, config)
        return _wrap_stream_with_observer(resolved, observer, mode, expect_stream=expect_stream)
    _inspect_usage_response(resolved, config, mode)
    return resolved


def _wrap_create_callable(
    inner_create: Callable[..., Any],
    prepare: Optional[Callable[[Mapping[str, Any]], dict[str, Any]]],
    inspect_config: _UsageInspectConfig,
    mode: _ProviderStreamMode,
    *,
    always_stream: bool = False,
) -> Callable[..., Any]:
    def _wrapped(*args: Any, **kwargs: Any) -> Any:
        expect_stream = always_stream
        if prepare is None:
            result = inner_create(*args, **kwargs)
        elif args and isinstance(args[0], Mapping) and not kwargs:
            if args[0].get("stream") is True:
                expect_stream = True
            prepared_first = prepare(args[0])
            result = inner_create(prepared_first, *args[1:])
        elif not args:
            if kwargs.get("stream") is True:
                expect_stream = True
            prepared_kwargs = prepare(kwargs)
            result = inner_create(**prepared_kwargs)
        else:
            if kwargs.get("stream") is True:
                expect_stream = True
            prepared_kwargs = prepare(kwargs) if kwargs else kwargs
            result = inner_create(*args, **prepared_kwargs)

        if inspect.isawaitable(result):

            async def _await_and_inspect(awaitable: Any) -> Any:
                resolved = await awaitable
                return _inspect_or_wrap_response(
                    resolved, inspect_config, mode, expect_stream=expect_stream
                )

            return _await_and_inspect(result)

        return _inspect_or_wrap_response(result, inspect_config, mode, expect_stream=expect_stream)

    return _wrapped


class _ClientProxyBase:
    """Transparent duck-typed delegating proxy supporting sync & async context managers."""

    def __init__(self, target: Any) -> None:
        object.__setattr__(self, "_target", target)

    def __getattr__(self, name: str) -> Any:
        return getattr(object.__getattribute__(self, "_target"), name)

    def __enter__(self) -> Any:
        object.__getattribute__(self, "_target").__enter__()
        return self

    def __exit__(self, *exc_info: Any) -> Any:
        return object.__getattribute__(self, "_target").__exit__(*exc_info)

    async def __aenter__(self) -> Any:
        await object.__getattribute__(self, "_target").__aenter__()
        return self

    async def __aexit__(self, *exc_info: Any) -> Any:
        return await object.__getattribute__(self, "_target").__aexit__(*exc_info)

    def __repr__(self) -> str:
        return f"{type(self).__name__}({object.__getattribute__(self, '_target')!r})"


class _CreateResourceProxy(_ClientProxyBase):
    def __init__(
        self,
        target: Any,
        prepare: Callable[[Mapping[str, Any]], dict[str, Any]],
        inspect_config: _UsageInspectConfig,
        mode: _ProviderStreamMode,
        *,
        intercept_stream: bool = False,
    ) -> None:
        super().__init__(target)
        object.__setattr__(self, "_prepare", prepare)
        object.__setattr__(self, "_inspect_config", inspect_config)
        object.__setattr__(self, "_mode", mode)
        object.__setattr__(self, "_intercept_stream", intercept_stream)

    def __getattr__(self, name: str) -> Any:
        target = object.__getattribute__(self, "_target")
        mode = object.__getattribute__(self, "_mode")
        if name == "create":
            inner_create = getattr(target, "create")
            if callable(inner_create):
                return _wrap_create_callable(
                    inner_create,
                    object.__getattribute__(self, "_prepare"),
                    object.__getattribute__(self, "_inspect_config"),
                    mode,
                )
        if name == "stream" and object.__getattribute__(self, "_intercept_stream"):
            inner_stream = getattr(target, "stream")
            if callable(inner_stream):
                return _wrap_create_callable(
                    inner_stream,
                    object.__getattribute__(self, "_prepare"),
                    object.__getattribute__(self, "_inspect_config"),
                    mode,
                    always_stream=True,
                )
        return getattr(target, name)


class _AnthropicClientProxy(_ClientProxyBase):
    def __init__(
        self,
        target: Any,
        prepare: Callable[[Mapping[str, Any]], dict[str, Any]],
        inspect_config: _UsageInspectConfig,
    ) -> None:
        super().__init__(target)
        object.__setattr__(self, "_prepare", prepare)
        object.__setattr__(self, "_inspect_config", inspect_config)

    def __getattr__(self, name: str) -> Any:
        target = object.__getattribute__(self, "_target")
        if name == "messages":
            raw_messages = getattr(target, "messages")
            if raw_messages is not None:
                return _CreateResourceProxy(
                    raw_messages,
                    object.__getattribute__(self, "_prepare"),
                    object.__getattribute__(self, "_inspect_config"),
                    "anthropic",
                    intercept_stream=True,
                )
            return raw_messages
        return getattr(target, name)


class _OpenAIChatProxy(_ClientProxyBase):
    def __init__(
        self,
        target: Any,
        prepare_chat: Callable[[Mapping[str, Any]], dict[str, Any]],
        inspect_config: _UsageInspectConfig,
    ) -> None:
        super().__init__(target)
        object.__setattr__(self, "_prepare_chat", prepare_chat)
        object.__setattr__(self, "_inspect_config", inspect_config)

    def __getattr__(self, name: str) -> Any:
        target = object.__getattribute__(self, "_target")
        if name == "completions":
            raw_completions = getattr(target, "completions")
            if raw_completions is not None:
                return _CreateResourceProxy(
                    raw_completions,
                    object.__getattribute__(self, "_prepare_chat"),
                    object.__getattribute__(self, "_inspect_config"),
                    "openai",
                )
            return raw_completions
        return getattr(target, name)


class _OpenAIClientProxy(_ClientProxyBase):
    def __init__(
        self,
        target: Any,
        prepare_chat: Callable[[Mapping[str, Any]], dict[str, Any]],
        prepare_responses: Callable[[Mapping[str, Any]], dict[str, Any]],
        inspect_config: _UsageInspectConfig,
    ) -> None:
        super().__init__(target)
        object.__setattr__(self, "_prepare_chat", prepare_chat)
        object.__setattr__(self, "_prepare_responses", prepare_responses)
        object.__setattr__(self, "_inspect_config", inspect_config)

    def __getattr__(self, name: str) -> Any:
        target = object.__getattribute__(self, "_target")
        if name == "chat":
            raw_chat = getattr(target, "chat")
            if raw_chat is not None:
                return _OpenAIChatProxy(
                    raw_chat,
                    object.__getattribute__(self, "_prepare_chat"),
                    object.__getattribute__(self, "_inspect_config"),
                )
            return raw_chat
        if name == "responses":
            raw_responses = getattr(target, "responses")
            if raw_responses is not None:
                return _CreateResourceProxy(
                    raw_responses,
                    object.__getattribute__(self, "_prepare_responses"),
                    object.__getattribute__(self, "_inspect_config"),
                    "openai",
                )
            return raw_responses
        return getattr(target, name)


class _GeminiModelsProxy(_ClientProxyBase):
    def __init__(
        self,
        target: Any,
        prepare: Optional[Callable[[Mapping[str, Any]], dict[str, Any]]],
        inspect_config: _UsageInspectConfig,
    ) -> None:
        super().__init__(target)
        object.__setattr__(self, "_prepare", prepare)
        object.__setattr__(self, "_inspect_config", inspect_config)

    def __getattr__(self, name: str) -> Any:
        target = object.__getattribute__(self, "_target")
        if name == "generate_content":
            inner = getattr(target, "generate_content")
            if callable(inner):
                return _wrap_create_callable(
                    inner,
                    object.__getattribute__(self, "_prepare"),
                    object.__getattribute__(self, "_inspect_config"),
                    "gemini",
                    always_stream=False,
                )
        if name == "generate_content_stream":
            inner = getattr(target, "generate_content_stream")
            if callable(inner):
                return _wrap_create_callable(
                    inner,
                    object.__getattribute__(self, "_prepare"),
                    object.__getattribute__(self, "_inspect_config"),
                    "gemini",
                    always_stream=True,
                )
        return getattr(target, name)


class _GeminiAioProxy(_ClientProxyBase):
    def __init__(
        self,
        target: Any,
        prepare: Optional[Callable[[Mapping[str, Any]], dict[str, Any]]],
        inspect_config: _UsageInspectConfig,
    ) -> None:
        super().__init__(target)
        object.__setattr__(self, "_prepare", prepare)
        object.__setattr__(self, "_inspect_config", inspect_config)

    def __getattr__(self, name: str) -> Any:
        target = object.__getattribute__(self, "_target")
        if name == "models":
            raw_models = getattr(target, "models")
            if raw_models is not None:
                return _GeminiModelsProxy(
                    raw_models,
                    object.__getattribute__(self, "_prepare"),
                    object.__getattribute__(self, "_inspect_config"),
                )
            return raw_models
        return getattr(target, name)


class _GeminiClientProxy(_ClientProxyBase):
    def __init__(
        self,
        target: Any,
        prepare: Optional[Callable[[Mapping[str, Any]], dict[str, Any]]],
        inspect_config: _UsageInspectConfig,
    ) -> None:
        super().__init__(target)
        object.__setattr__(self, "_prepare", prepare)
        object.__setattr__(self, "_inspect_config", inspect_config)

    def __getattr__(self, name: str) -> Any:
        target = object.__getattribute__(self, "_target")
        if name == "models":
            raw_models = getattr(target, "models")
            if raw_models is not None:
                return _GeminiModelsProxy(
                    raw_models,
                    object.__getattribute__(self, "_prepare"),
                    object.__getattribute__(self, "_inspect_config"),
                )
            return raw_models
        if name == "aio":
            raw_aio = getattr(target, "aio")
            if raw_aio is not None:
                return _GeminiAioProxy(
                    raw_aio,
                    object.__getattribute__(self, "_prepare"),
                    object.__getattribute__(self, "_inspect_config"),
                )
            return raw_aio
        return getattr(target, name)


def wrap_anthropic(
    client: _ClientT,
    *,
    ttl: AnthropicCacheTtl = "5m",
    canonicalize_tools: bool = True,
    cache_tools: bool = True,
    cache_system: bool = True,
    on_volatile_warning: Optional[Callable[[list[str]], None]] = None,
    warn_on_cache_thrash: Union[bool, Callable[[CacheThrashWarning], None]] = True,
    on_cache_health: Optional[Callable[[ProviderCacheHealth], None]] = None,
    context: Optional[str] = None,
    warn_on_cold_write: bool = False,
    min_write_tokens: int = _DEFAULT_MIN_WRITE_TOKENS,
    logger: Optional[logging.Logger] = None,
) -> _ClientT:
    """Lightweight, zero-dependency duck-typed wrapper around any official
    Anthropic Python SDK client (both sync ``Anthropic`` and async
    ``AsyncAnthropic``).

    Intercepts ``client.messages.create(...)`` and ``client.messages.stream(...)``
    (when present) to apply :func:`prepare_anthropic_cache` on outbound parameters
    and passively inspects usage — on both non-streaming responses and streaming
    iterators/context managers (``message_start.message.usage``,
    ``message_delta.usage``, ``get_final_message()``) — via
    :func:`extract_provider_cache_health_from_usage` (invoking
    :func:`warn_on_cache_thrash` and/or ``on_cache_health`` without mutating
    yielded events). All other attributes and methods on ``client`` are preserved
    transparently.
    """
    inspect_config = _build_inspect_config(
        warn_on_cache_thrash=warn_on_cache_thrash,
        on_cache_health=on_cache_health,
        context=context,
        warn_on_cold_write=warn_on_cold_write,
        min_write_tokens=min_write_tokens,
        logger=logger,
    )

    def _prepare(params: Mapping[str, Any]) -> dict[str, Any]:
        return prepare_anthropic_cache(
            params,
            ttl=ttl,
            canonicalize_tools=canonicalize_tools,
            cache_tools=cache_tools,
            cache_system=cache_system,
            on_volatile_warning=on_volatile_warning,
        )

    return cast(_ClientT, _AnthropicClientProxy(client, _prepare, inspect_config))


def wrap_openai(
    client: _ClientT,
    *,
    namespace: Optional[str] = None,
    retention: Optional[OpenAIPromptCacheRetention] = None,
    canonicalize_tools: bool = True,
    warn_on_cache_thrash: Union[bool, Callable[[CacheThrashWarning], None]] = True,
    on_cache_health: Optional[Callable[[ProviderCacheHealth], None]] = None,
    context: Optional[str] = None,
    warn_on_cold_write: bool = False,
    min_write_tokens: int = _DEFAULT_MIN_WRITE_TOKENS,
    logger: Optional[logging.Logger] = None,
) -> _ClientT:
    """Lightweight, zero-dependency duck-typed wrapper around any official OpenAI
    Python SDK client (both sync ``OpenAI`` and async ``AsyncOpenAI``).

    Intercepts both ``client.chat.completions.create(...)`` and
    ``client.responses.create(...)`` to apply :func:`prepare_openai_cache` on
    outbound parameters (including automatic ``stream_options={"include_usage": True}``
    for streaming Chat Completions unless explicitly disabled) and passively
    inspects usage on both non-streaming responses and streaming iterators
    (``chunk.usage`` / Responses ``response.completed`` ``event.response.usage``)
    via :func:`extract_provider_cache_health_from_usage` (invoking
    :func:`warn_on_cache_thrash` and/or ``on_cache_health`` while yielding every
    chunk unmodified). All other attributes and methods on ``client`` are
    preserved transparently.
    """
    inspect_config = _build_inspect_config(
        warn_on_cache_thrash=warn_on_cache_thrash,
        on_cache_health=on_cache_health,
        context=context,
        warn_on_cold_write=warn_on_cold_write,
        min_write_tokens=min_write_tokens,
        logger=logger,
    )

    def _prepare_chat(params: Mapping[str, Any]) -> dict[str, Any]:
        return _prepare_openai_cache_internal(
            params,
            namespace=namespace,
            retention=retention,
            canonicalize_tools=canonicalize_tools,
            stream_options_policy="chat",
        )

    def _prepare_responses(params: Mapping[str, Any]) -> dict[str, Any]:
        return _prepare_openai_cache_internal(
            params,
            namespace=namespace,
            retention=retention,
            canonicalize_tools=canonicalize_tools,
            stream_options_policy="responses",
        )

    return cast(
        _ClientT,
        _OpenAIClientProxy(client, _prepare_chat, _prepare_responses, inspect_config),
    )


def wrap_gemini(
    client: _ClientT,
    *,
    canonicalize_tools: bool = True,
    on_volatile_warning: Optional[Callable[[list[str]], None]] = None,
    warn_on_cache_thrash: Union[bool, Callable[[CacheThrashWarning], None]] = True,
    on_cache_health: Optional[Callable[[ProviderCacheHealth], None]] = None,
    context: Optional[str] = None,
    warn_on_cold_write: bool = False,
    min_write_tokens: int = _DEFAULT_MIN_WRITE_TOKENS,
    logger: Optional[logging.Logger] = None,
) -> _ClientT:
    """Lightweight, zero-dependency duck-typed wrapper around any official Google
    Gemini ``google-genai`` Python SDK client (both sync ``client.models.*`` and
    async ``client.aio.models.*``).

    Intercepts ``models.generate_content(...)`` and
    ``models.generate_content_stream(...)`` to:
    - Apply :func:`prepare_gemini_cache` on outbound parameters (deterministically
      canonicalizing ``tools`` / ``functionDeclarations`` when
      ``canonicalize_tools=True``, and invoking ``on_volatile_warning`` when
      volatile markers appear in ``systemInstruction`` / ``system_instruction``)
      without mutating caller inputs;
    - Extract prompt-cache health from ``response.usage_metadata`` / streaming
      ``chunk.usage_metadata`` via :func:`extract_provider_cache_health_from_usage`
      and feed ``on_cache_health`` / :func:`warn_on_cache_thrash` while returning
      responses and stream chunks completely unmodified.

    All other attributes and methods on ``client`` are preserved transparently.
    """
    inspect_config = _build_inspect_config(
        warn_on_cache_thrash=warn_on_cache_thrash,
        on_cache_health=on_cache_health,
        context=context,
        warn_on_cold_write=warn_on_cold_write,
        min_write_tokens=min_write_tokens,
        logger=logger,
    )

    def _prepare_gemini(params: Mapping[str, Any]) -> dict[str, Any]:
        return prepare_gemini_cache(
            params,
            canonicalize_tools=canonicalize_tools,
            on_volatile_warning=on_volatile_warning,
            build_cached_content=False,
        ).payload

    return cast(_ClientT, _GeminiClientProxy(client, _prepare_gemini, inspect_config))
