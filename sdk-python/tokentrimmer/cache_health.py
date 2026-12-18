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


# --- Standalone zero-lock-in cache-hygiene wrappers -------------------------

AnthropicCacheTtl = Literal["5m", "1h"]
OpenAIPromptCacheRetention = Literal["in_memory", "24h"]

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
    - Never mutates the caller's mapping or nested containers.
    """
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

    return out


_EMPTY_CACHE_HEALTH = ProviderCacheHealth(
    read_tokens=None,
    write_tokens=None,
    status=None,
    saved_usd=None,
    hit_ratio=None,
    is_thrashing=False,
)


def extract_provider_cache_health_from_usage(usage: Any) -> ProviderCacheHealth:
    """Extract :class:`ProviderCacheHealth` directly from a native provider
    ``response.usage`` object or dict (zero TokenTrimmer Gateway required).

    Supports:
    - Native Anthropic Messages API (``cache_read_input_tokens``,
      ``cache_creation_input_tokens``, ``cache_creation.{ephemeral_5m_input_tokens,
      ephemeral_1h_input_tokens}``, ``input_tokens``)
    - Native OpenAI Chat Completions (``prompt_tokens_details.cached_tokens``,
      ``prompt_tokens``)
    - Native OpenAI Responses API (``input_tokens_details.cached_tokens``,
      ``input_tokens``)

    Returns the exact same :class:`ProviderCacheHealth` shape as
    :func:`extract_provider_cache_health` so :func:`warn_on_cache_thrash` works
    out of the box.
    """
    if usage is None or isinstance(usage, (str, bytes, int, float, bool)):
        return _EMPTY_CACHE_HEALTH

    # 1. Anthropic native usage.
    anthropic_read = _parse_non_neg_int(_read_attr_or_key(usage, "cache_read_input_tokens"))
    anthropic_write = _parse_non_neg_int(_read_attr_or_key(usage, "cache_creation_input_tokens"))
    if anthropic_write is None:
        cc = _read_attr_or_key(usage, "cache_creation")
        if cc is not None and not isinstance(cc, (str, bytes, int, float, bool)):
            w5m = _parse_non_neg_int(_read_attr_or_key(cc, "ephemeral_5m_input_tokens"))
            w1h = _parse_non_neg_int(_read_attr_or_key(cc, "ephemeral_1h_input_tokens"))
            if w5m is not None or w1h is not None:
                anthropic_write = (w5m or 0) + (w1h or 0)
    if anthropic_read is not None or anthropic_write is not None:
        return _build_health(anthropic_read or 0, anthropic_write or 0, None, None)

    # 2. OpenAI Chat Completions (`prompt_tokens_details.cached_tokens`, `prompt_tokens`).
    prompt_details = _read_attr_or_key(usage, "prompt_tokens_details")
    if prompt_details is not None and not isinstance(prompt_details, (str, bytes, int, float, bool)):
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
    if input_details is not None and not isinstance(input_details, (str, bytes, int, float, bool)):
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

    # 4. Flat `cached_tokens` fallback.
    flat_cached = _parse_non_neg_int(_read_attr_or_key(usage, "cached_tokens"))
    if flat_cached is not None:
        total_prompt = _parse_non_neg_int(
            _read_attr_or_key(usage, "prompt_tokens")
        ) or _parse_non_neg_int(_read_attr_or_key(usage, "input_tokens"))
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


def _inspect_usage_response(response: Any, config: _UsageInspectConfig) -> None:
    if response is None or isinstance(response, (str, bytes, int, float, bool)):
        return
    usage = _read_attr_or_key(response, "usage")
    if usage is None or isinstance(usage, (str, bytes, int, float, bool)):
        return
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


def _wrap_create_callable(
    inner_create: Callable[..., Any],
    prepare: Callable[[Mapping[str, Any]], dict[str, Any]],
    inspect_config: _UsageInspectConfig,
) -> Callable[..., Any]:
    def _wrapped(*args: Any, **kwargs: Any) -> Any:
        if args and isinstance(args[0], Mapping) and not kwargs:
            prepared_first = prepare(args[0])
            result = inner_create(prepared_first, *args[1:])
        elif not args:
            prepared_kwargs = prepare(kwargs)
            result = inner_create(**prepared_kwargs)
        else:
            prepared_kwargs = prepare(kwargs) if kwargs else kwargs
            result = inner_create(*args, **prepared_kwargs)

        if inspect.isawaitable(result):

            async def _await_and_inspect(awaitable: Any) -> Any:
                resolved = await awaitable
                _inspect_usage_response(resolved, inspect_config)
                return resolved

            return _await_and_inspect(result)

        _inspect_usage_response(result, inspect_config)
        return result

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
    ) -> None:
        super().__init__(target)
        object.__setattr__(self, "_prepare", prepare)
        object.__setattr__(self, "_inspect_config", inspect_config)

    def __getattr__(self, name: str) -> Any:
        target = object.__getattribute__(self, "_target")
        if name == "create":
            inner_create = getattr(target, "create")
            if callable(inner_create):
                return _wrap_create_callable(
                    inner_create,
                    object.__getattribute__(self, "_prepare"),
                    object.__getattribute__(self, "_inspect_config"),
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
                )
            return raw_messages
        return getattr(target, name)


class _OpenAIChatProxy(_ClientProxyBase):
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
        if name == "completions":
            raw_completions = getattr(target, "completions")
            if raw_completions is not None:
                return _CreateResourceProxy(
                    raw_completions,
                    object.__getattribute__(self, "_prepare"),
                    object.__getattribute__(self, "_inspect_config"),
                )
            return raw_completions
        return getattr(target, name)


class _OpenAIClientProxy(_ClientProxyBase):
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
        if name == "chat":
            raw_chat = getattr(target, "chat")
            if raw_chat is not None:
                return _OpenAIChatProxy(
                    raw_chat,
                    object.__getattribute__(self, "_prepare"),
                    object.__getattribute__(self, "_inspect_config"),
                )
            return raw_chat
        if name == "responses":
            raw_responses = getattr(target, "responses")
            if raw_responses is not None:
                return _CreateResourceProxy(
                    raw_responses,
                    object.__getattribute__(self, "_prepare"),
                    object.__getattribute__(self, "_inspect_config"),
                )
            return raw_responses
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

    Intercepts ``client.messages.create(...)`` to apply
    :func:`prepare_anthropic_cache` on outbound parameters and inspects
    ``response.usage`` via :func:`extract_provider_cache_health_from_usage`
    (invoking :func:`warn_on_cache_thrash` and/or ``on_cache_health``, while
    safely no-oping on streaming responses that lack ``.usage``). All other
    attributes and methods on ``client`` are preserved transparently.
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
    outbound parameters and inspects ``response.usage`` via
    :func:`extract_provider_cache_health_from_usage` (invoking
    :func:`warn_on_cache_thrash` and/or ``on_cache_health``, while safely
    no-oping on streaming responses that lack ``.usage``). All other attributes
    and methods on ``client`` are preserved transparently.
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
        return prepare_openai_cache(
            params,
            namespace=namespace,
            retention=retention,
            canonicalize_tools=canonicalize_tools,
        )

    return cast(_ClientT, _OpenAIClientProxy(client, _prepare, inspect_config))
