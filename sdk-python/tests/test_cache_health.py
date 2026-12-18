"""Tests for TokenTrimmer Python SDK prompt-cache health, thrash warning,
and deterministic tool-schema canonicalization helpers.
"""

from __future__ import annotations

import copy
import json
import logging
from types import MappingProxyType

import httpx
import pytest
import respx

import tokentrimmer
from tokentrimmer import (
    CacheThrashWarning,
    ProviderCacheHealth,
    StreamCost,
    TokenTrimmer,
    TokenTrimmerMeta,
    canonicalize_tools,
    classify_provider_cache_status,
    extract_provider_cache_health,
    provider_cache_health_from_stream,
    warn_on_cache_thrash,
)

GATEWAY = "http://gw.test/v1"

COMPLETION_JSON = {
    "id": "chatcmpl-cache-1",
    "object": "chat.completion",
    "created": 1,
    "model": "claude-sonnet-4-5",
    "choices": [
        {
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop",
        }
    ],
    "usage": {"prompt_tokens": 10000, "completion_tokens": 50, "total_tokens": 10050},
}


def _make_sse(usage_payload: dict) -> str:
    return (
        'data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,'
        '"model":"claude-sonnet-4-5","choices":[{"index":0,"delta":{"content":"hi"},'
        '"finish_reason":null}]}\n\n'
        'data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,'
        '"model":"claude-sonnet-4-5","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\n'
        f"event: tokentrimmer.usage\ndata: {json.dumps(usage_payload)}\n\n"
        "data: [DONE]\n\n"
    )


def test_top_level_exports():
    expected = {
        "ProviderCacheStatus",
        "ProviderCacheHealth",
        "CacheThrashWarning",
        "classify_provider_cache_status",
        "extract_provider_cache_health",
        "provider_cache_health_from_stream",
        "warn_on_cache_thrash",
        "canonicalize_tools",
    }
    assert expected.issubset(set(tokentrimmer.__all__))
    for name in expected:
        assert hasattr(tokentrimmer, name)


# --- classify_provider_cache_status -----------------------------------------


def test_classify_provider_cache_status_all_branches():
    assert classify_provider_cache_status(0, 0) is None
    assert classify_provider_cache_status(8192, 0) == "hit"
    assert classify_provider_cache_status(0, 4096) == "write"
    assert classify_provider_cache_status(4096, 4096) == "hit-and-write"
    assert classify_provider_cache_status(8192, 2048) == "hit-and-write"
    assert classify_provider_cache_status(1024, 8192) == "thrash"
    assert classify_provider_cache_status(4095, 4096) == "thrash"


@pytest.mark.parametrize(
    ("read_tokens", "write_tokens"),
    [
        (-1, 0),
        (0, -10),
        (-5, -5),
        (True, 0),
        (0, False),
        (1.5, 0),
        (0, float("nan")),
        (float("inf"), 0),
        ("100", 0),
        (None, 0),
    ],
)
def test_classify_provider_cache_status_rejects_invalid_inputs(read_tokens, write_tokens):
    assert classify_provider_cache_status(read_tokens, write_tokens) is None


# --- extract_provider_cache_health ------------------------------------------


def test_extract_provider_cache_health_from_httpx_headers():
    headers = httpx.Headers(
        {
            "X-TokenTrimmer-Provider-Cache-Read-Tokens": "8000",
            "X-TokenTrimmer-Provider-Cache-Write-Tokens": "2000",
            "X-TokenTrimmer-Provider-Cache-Status": "hit-and-write",
            "X-TokenTrimmer-Provider-Cache-Saved-Usd": "0.0185",
        }
    )
    health = extract_provider_cache_health(headers)
    assert health == ProviderCacheHealth(
        read_tokens=8000,
        write_tokens=2000,
        status="hit-and-write",
        saved_usd=0.0185,
        hit_ratio=pytest.approx(0.8),
        is_thrashing=False,
    )


def test_extract_provider_cache_health_from_mixed_case_dict():
    health = extract_provider_cache_health(
        {
            "X-TokenTrimmer-Provider-Cache-Read-Tokens": "1000",
            "x-TOKENTRIMMER-provider-cache-write-tokens": "9000",
            "X-TOKENTRIMMER-PROVIDER-CACHE-STATUS": "THRASH",
            "X-TokenTrimmer-Provider-Cache-Saved-Usd": "0.0012",
        }
    )
    assert health.read_tokens == 1000
    assert health.write_tokens == 9000
    assert health.status == "thrash"
    assert health.saved_usd == pytest.approx(0.0012)
    assert health.hit_ratio == pytest.approx(0.1)
    assert health.is_thrashing is True


def test_extract_provider_cache_health_from_tuple_list():
    health = extract_provider_cache_health(
        [
            ("Content-Type", "application/json"),
            ("X-TokenTrimmer-Provider-Cache-Read-Tokens", "12000"),
            ("x-tokentrimmer-provider-cache-write-tokens", "0"),
            ("X-TokenTrimmer-Provider-Cache-Status", "hit"),
            ("x-tokentrimmer-provider-cache-saved-usd", "0.032"),
        ]
    )
    assert health == ProviderCacheHealth(
        read_tokens=12000,
        write_tokens=0,
        status="hit",
        saved_usd=0.032,
        hit_ratio=1.0,
        is_thrashing=False,
    )


def test_extract_provider_cache_health_falls_back_when_status_absent_or_invalid():
    omitted = extract_provider_cache_health(
        {
            "x-tokentrimmer-provider-cache-read-tokens": "500",
            "x-tokentrimmer-provider-cache-write-tokens": "4500",
        }
    )
    assert omitted.status == "thrash"
    assert omitted.is_thrashing is True
    assert omitted.hit_ratio == pytest.approx(0.1)

    invalid_status = extract_provider_cache_health(
        {
            "x-tokentrimmer-provider-cache-read-tokens": "5000",
            "x-tokentrimmer-provider-cache-write-tokens": "0",
            "x-tokentrimmer-provider-cache-status": "bogus-status",
        }
    )
    assert invalid_status.status == "hit"
    assert invalid_status.is_thrashing is False
    assert invalid_status.hit_ratio == 1.0


def test_extract_provider_cache_health_missing_and_malformed():
    empty = ProviderCacheHealth(
        read_tokens=None,
        write_tokens=None,
        status=None,
        saved_usd=None,
        hit_ratio=None,
        is_thrashing=False,
    )
    assert extract_provider_cache_health({}) == empty
    assert extract_provider_cache_health(None) == empty  # type: ignore[arg-type]

    malformed = extract_provider_cache_health(
        {
            "x-tokentrimmer-provider-cache-read-tokens": "-100",
            "x-tokentrimmer-provider-cache-write-tokens": "12.5",
            "x-tokentrimmer-provider-cache-status": "invalid",
            "x-tokentrimmer-provider-cache-saved-usd": "-0.5",
        }
    )
    assert malformed == empty

    # Rejects booleans even when passed inside a mapping at runtime.
    bools = extract_provider_cache_health(
        {
            "x-tokentrimmer-provider-cache-read-tokens": True,  # type: ignore[dict-item]
            "x-tokentrimmer-provider-cache-write-tokens": False,  # type: ignore[dict-item]
            "x-tokentrimmer-provider-cache-saved-usd": True,  # type: ignore[dict-item]
        }
    )
    assert bools == empty

    zero_tokens = extract_provider_cache_health(
        {
            "x-tokentrimmer-provider-cache-read-tokens": "0",
            "x-tokentrimmer-provider-cache-write-tokens": "0",
            "x-tokentrimmer-provider-cache-saved-usd": "0",
        }
    )
    assert zero_tokens == ProviderCacheHealth(
        read_tokens=0,
        write_tokens=0,
        status=None,
        saved_usd=0.0,
        hit_ratio=None,
        is_thrashing=False,
    )


# --- provider_cache_health_from_stream --------------------------------------


def test_provider_cache_health_from_stream():
    hit_cost = StreamCost(
        cost_usd=0.005,
        baseline_cost_usd=0.02,
        saved_usd=0.015,
        provider_cache_saved_usd=0.045,
        input_tokens=16000,
        output_tokens=100,
        cached_tokens=16000,
        provider_cache_read_tokens=16000,
        provider_cache_write_tokens=0,
        provider_cache_status="hit",
    )
    assert provider_cache_health_from_stream(hit_cost) == ProviderCacheHealth(
        read_tokens=16000,
        write_tokens=0,
        status="hit",
        saved_usd=0.045,
        hit_ratio=1.0,
        is_thrashing=False,
    )
    assert hit_cost.provider_cache == provider_cache_health_from_stream(hit_cost)

    thrash_dict = {
        "provider_cache_read_tokens": 1000,
        "provider_cache_write_tokens": 9000,
        "provider_cache_status": "thrash",
        "provider_cache_saved_usd": 0.001,
    }
    thrash_health = provider_cache_health_from_stream(thrash_dict)
    assert thrash_health.status == "thrash"
    assert thrash_health.is_thrashing is True
    assert thrash_health.hit_ratio == pytest.approx(0.1)

    empty = ProviderCacheHealth(
        read_tokens=None,
        write_tokens=None,
        status=None,
        saved_usd=None,
        hit_ratio=None,
        is_thrashing=False,
    )
    assert provider_cache_health_from_stream(None) == empty
    assert provider_cache_health_from_stream({}) == empty


# --- warn_on_cache_thrash ---------------------------------------------------


def test_warn_on_cache_thrash_fires_with_callback_and_context():
    health = extract_provider_cache_health(
        {
            "x-tokentrimmer-provider-cache-read-tokens": "1000",
            "x-tokentrimmer-provider-cache-write-tokens": "9000",
            "x-tokentrimmer-provider-cache-status": "thrash",
        }
    )
    captured: list[CacheThrashWarning] = []
    emitted = warn_on_cache_thrash(
        health,
        context="coding-agent",
        on_warning=captured.append,
    )

    assert emitted is not None
    assert len(captured) == 1
    assert captured[0] == emitted
    assert emitted.status == "thrash"
    assert emitted.read_tokens == 1000
    assert emitted.write_tokens == 9000
    assert emitted.hit_ratio == pytest.approx(0.1)
    assert "[TokenTrimmer:coding-agent]" in emitted.message
    assert "9000" in emitted.message
    assert "1000" in emitted.message
    assert "canonicalize_tools()" in emitted.remediation
    assert "timestamps" in emitted.remediation
    assert "UUIDs" in emitted.remediation
    assert "tt-inspect --fix" in emitted.remediation


def test_warn_on_cache_thrash_logs_to_custom_and_default_logger(caplog):
    health = extract_provider_cache_health(
        {
            "x-tokentrimmer-provider-cache-read-tokens": "500",
            "x-tokentrimmer-provider-cache-write-tokens": "8500",
            "x-tokentrimmer-provider-cache-status": "thrash",
        }
    )
    custom_logger = logging.getLogger("test.custom.cache_health")
    with caplog.at_level(logging.WARNING, logger="test.custom.cache_health"):
        warning = warn_on_cache_thrash(health, logger=custom_logger)
    assert warning is not None
    assert any("Prompt cache thrashing detected" in rec.message for rec in caplog.records)

    caplog.clear()
    with caplog.at_level(logging.WARNING, logger="tokentrimmer.cache_health"):
        default_warning = warn_on_cache_thrash(health)
    assert default_warning is not None
    assert any("Prompt cache thrashing detected" in rec.message for rec in caplog.records)


def test_warn_on_cache_thrash_silent_when_healthy_or_cold_write_default():
    captured: list[CacheThrashWarning] = []
    hit = extract_provider_cache_health(
        {
            "x-tokentrimmer-provider-cache-read-tokens": "9000",
            "x-tokentrimmer-provider-cache-write-tokens": "0",
            "x-tokentrimmer-provider-cache-status": "hit",
        }
    )
    cold_write = extract_provider_cache_health(
        {
            "x-tokentrimmer-provider-cache-read-tokens": "0",
            "x-tokentrimmer-provider-cache-write-tokens": "6000",
            "x-tokentrimmer-provider-cache-status": "write",
        }
    )
    assert warn_on_cache_thrash(hit, on_warning=captured.append) is None
    assert warn_on_cache_thrash(cold_write, on_warning=captured.append) is None
    assert (
        warn_on_cache_thrash(extract_provider_cache_health({}), on_warning=captured.append)
        is None
    )
    assert captured == []


def test_warn_on_cache_thrash_cold_write_opt_in():
    captured: list[CacheThrashWarning] = []
    small_write = extract_provider_cache_health(
        {
            "x-tokentrimmer-provider-cache-read-tokens": "0",
            "x-tokentrimmer-provider-cache-write-tokens": "2048",
            "x-tokentrimmer-provider-cache-status": "write",
        }
    )
    large_write = extract_provider_cache_health(
        {
            "x-tokentrimmer-provider-cache-read-tokens": "0",
            "x-tokentrimmer-provider-cache-write-tokens": "6000",
            "x-tokentrimmer-provider-cache-status": "write",
        }
    )

    assert (
        warn_on_cache_thrash(
            small_write, warn_on_cold_write=True, on_warning=captured.append
        )
        is None
    )
    assert len(captured) == 0

    w1 = warn_on_cache_thrash(
        large_write, warn_on_cold_write=True, on_warning=captured.append
    )
    assert w1 is not None
    assert w1.status == "write"
    assert w1.write_tokens == 6000
    assert len(captured) == 1

    w2 = warn_on_cache_thrash(
        small_write,
        warn_on_cold_write=True,
        min_write_tokens=1024,
        on_warning=captured.append,
    )
    assert w2 is not None
    assert len(captured) == 2


# --- canonicalize_tools -----------------------------------------------------


def test_canonicalize_tools_openai_deterministic_and_preserves_nested_lists():
    order_a = [
        {
            "type": "function",
            "function": {
                "parameters": {
                    "required": ["path", "encoding"],
                    "properties": {
                        "encoding": {"enum": ["utf8", "ascii", "base64"], "type": "string"},
                        "path": {"type": "string", "description": "File path"},
                    },
                    "type": "object",
                },
                "name": "read_file",
                "description": "Read a file from disk",
            },
        },
        {
            "type": "function",
            "function": {
                "name": "apply_patch",
                "description": "Apply a unified diff",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "dry_run": {"default": False, "type": "boolean"},
                        "diff": {"type": "string"},
                    },
                    "required": ["diff"],
                },
            },
        },
    ]

    order_b = [
        {
            "function": {
                "description": "Apply a unified diff",
                "name": "apply_patch",
                "parameters": {
                    "properties": {
                        "diff": {"type": "string"},
                        "dry_run": {"type": "boolean", "default": False},
                    },
                    "required": ["diff"],
                    "type": "object",
                },
            },
            "type": "function",
        },
        {
            "function": {
                "description": "Read a file from disk",
                "name": "read_file",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"description": "File path", "type": "string"},
                        "encoding": {"type": "string", "enum": ["utf8", "ascii", "base64"]},
                    },
                    "required": ["path", "encoding"],
                },
            },
            "type": "function",
        },
    ]

    canon_a = canonicalize_tools(order_a)
    canon_b = canonicalize_tools(order_b)

    assert json.dumps(canon_a) == json.dumps(canon_b)
    assert [t["function"]["name"] for t in canon_a] == ["apply_patch", "read_file"]
    read_params = canon_a[1]["function"]["parameters"]
    assert list(read_params.keys()) == ["properties", "required", "type"]
    assert read_params["required"] == ["path", "encoding"]
    assert read_params["properties"]["encoding"]["enum"] == ["utf8", "ascii", "base64"]


def test_canonicalize_tools_anthropic_deterministic():
    anthropic_a = [
        {
            "input_schema": {
                "required": ["query", "limit"],
                "properties": {
                    "limit": {"type": "integer", "minimum": 1},
                    "query": {"type": "string"},
                },
                "type": "object",
            },
            "description": "Search docs",
            "name": "search_docs",
        },
        {
            "name": "bash",
            "description": "Run a shell command",
            "input_schema": {
                "type": "object",
                "properties": {"cmd": {"type": "string"}},
                "required": ["cmd"],
            },
        },
    ]
    anthropic_b = [
        {
            "description": "Run a shell command",
            "input_schema": {
                "properties": {"cmd": {"type": "string"}},
                "required": ["cmd"],
                "type": "object",
            },
            "name": "bash",
        },
        {
            "name": "search_docs",
            "description": "Search docs",
            "input_schema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "limit": {"minimum": 1, "type": "integer"},
                },
                "required": ["query", "limit"],
            },
        },
    ]

    canon_a = canonicalize_tools(anthropic_a)
    canon_b = canonicalize_tools(anthropic_b)
    assert json.dumps(canon_a) == json.dumps(canon_b)
    assert [t["name"] for t in canon_a] == ["bash", "search_docs"]


def test_canonicalize_tools_non_mutating_and_tie_breaking():
    assert canonicalize_tools([]) == []

    inner = {"z": 1, "a": None, "arr": ["z", "a", "m"]}
    original = [
        MappingProxyType({"name": "zeta", "meta": inner}),
        {"name": "alpha", "meta": {"b": True, "a": False}},
    ]
    original_inner_copy = copy.deepcopy(inner)

    result = canonicalize_tools(original)
    assert result[0] == {"meta": {"a": False, "b": True}, "name": "alpha"}
    assert result[1] == {"meta": {"a": None, "arr": ["z", "a", "m"], "z": 1}, "name": "zeta"}
    assert list(result[1]["meta"].keys()) == ["a", "arr", "z"]
    # Mutating output does not touch input
    result[1]["meta"]["arr"].append("mutated")
    assert inner == original_inner_copy
    assert list(inner.keys()) == ["z", "a", "arr"]

    dup_a = [
        {"name": "dup", "version": 2},
        {"name": "dup", "version": 1},
        {"type": "file_search"},
        {"type": "code_interpreter"},
    ]
    dup_b = [
        {"type": "code_interpreter"},
        {"name": "dup", "version": 1},
        {"type": "file_search"},
        {"name": "dup", "version": 2},
    ]
    assert json.dumps(canonicalize_tools(dup_a)) == json.dumps(canonicalize_tools(dup_b))
    assert canonicalize_tools(dup_a) == [
        {"name": "dup", "version": 1},
        {"name": "dup", "version": 2},
        {"type": "code_interpreter"},
        {"type": "file_search"},
    ]


# --- TokenTrimmer client integration ----------------------------------------


@respx.mock
def test_client_non_streaming_surfaces_provider_cache_fields_and_property():
    respx.post(f"{GATEWAY}/chat/completions").mock(
        return_value=httpx.Response(
            200,
            headers={
                "x-tokentrimmer-trace-id": "trace-cache-1",
                "x-tokentrimmer-cost-usd": "0.012",
                "x-tokentrimmer-provider-cache-read-tokens": "8000",
                "x-tokentrimmer-provider-cache-write-tokens": "2000",
                "x-tokentrimmer-provider-cache-status": "hit-and-write",
                "x-tokentrimmer-provider-cache-saved-usd": "0.0192",
            },
            json=COMPLETION_JSON,
        )
    )
    client = TokenTrimmer(api_key="tt_test_x", base_url=GATEWAY)
    resp = client.chat.completions.create(
        model="claude-sonnet-4-5",
        messages=[{"role": "user", "content": "hi"}],
    )

    meta: TokenTrimmerMeta = resp.tt
    assert meta.provider_cache_read_tokens == 8000
    assert meta.provider_cache_write_tokens == 2000
    assert meta.provider_cache_status == "hit-and-write"
    assert meta.provider_cache_saved_usd == pytest.approx(0.0192)
    assert meta.provider_cache == ProviderCacheHealth(
        read_tokens=8000,
        write_tokens=2000,
        status="hit-and-write",
        saved_usd=pytest.approx(0.0192),
        hit_ratio=pytest.approx(0.8),
        is_thrashing=False,
    )


@respx.mock
def test_client_streaming_surfaces_provider_cache_fields_and_property():
    sse = _make_sse(
        {
            "cost_usd": 0.005,
            "baseline_cost_usd": 0.02,
            "saved_usd": 0.015,
            "provider_cache_saved_usd": 0.0042,
            "input_tokens": 10000,
            "output_tokens": 50,
            "cached_tokens": 8000,
            "provider_cache_read_tokens": 8000,
            "provider_cache_write_tokens": 1000,
            "provider_cache_status": "hit-and-write",
        }
    )
    respx.post(f"{GATEWAY}/chat/completions").mock(
        return_value=httpx.Response(
            200,
            headers={"content-type": "text/event-stream"},
            content=sse,
        )
    )
    client = TokenTrimmer(api_key="tt_test_x", base_url=GATEWAY)
    stream = client.chat.completions.create(
        model="claude-sonnet-4-5",
        messages=[{"role": "user", "content": "hi"}],
        stream=True,
    )
    list(stream)

    assert stream.tt is not None
    assert stream.tt.provider_cache_read_tokens == 8000
    assert stream.tt.provider_cache_write_tokens == 1000
    assert stream.tt.provider_cache_status == "hit-and-write"
    assert stream.tt.provider_cache_saved_usd == pytest.approx(0.0042)
    assert stream.tt.provider_cache.hit_ratio == pytest.approx(8000 / 9000)
    assert stream.tt.provider_cache.is_thrashing is False


@respx.mock
def test_client_warn_on_cache_thrash_non_streaming_and_streaming():
    respx.post(f"{GATEWAY}/chat/completions").mock(
        return_value=httpx.Response(
            200,
            headers={
                "x-tokentrimmer-provider-cache-read-tokens": "500",
                "x-tokentrimmer-provider-cache-write-tokens": "9500",
                "x-tokentrimmer-provider-cache-status": "thrash",
            },
            json=COMPLETION_JSON,
        )
    )
    warnings: list[CacheThrashWarning] = []
    client = TokenTrimmer(
        api_key="tt_test_x",
        base_url=GATEWAY,
        warn_on_cache_thrash=warnings.append,
    )
    client.chat.completions.create(
        model="claude-sonnet-4-5",
        messages=[{"role": "user", "content": "hi"}],
    )
    assert len(warnings) == 1
    assert warnings[0].status == "thrash"
    assert warnings[0].write_tokens == 9500

    # Streaming thrash
    sse = _make_sse(
        {
            "cost_usd": 0.03,
            "baseline_cost_usd": 0.03,
            "saved_usd": 0.0,
            "provider_cache_saved_usd": 0.0005,
            "input_tokens": 10000,
            "output_tokens": 40,
            "cached_tokens": 1000,
            "provider_cache_read_tokens": 1000,
            "provider_cache_write_tokens": 9000,
            "provider_cache_status": "thrash",
        }
    )
    respx.post(f"{GATEWAY}/chat/completions").mock(
        return_value=httpx.Response(
            200,
            headers={"content-type": "text/event-stream"},
            content=sse,
        )
    )
    stream = client.chat.completions.create(
        model="claude-sonnet-4-5",
        messages=[{"role": "user", "content": "hi"}],
        stream=True,
    )
    assert len(warnings) == 1  # not yet drained
    list(stream)
    assert len(warnings) == 2
    assert warnings[1].status == "thrash"
    assert warnings[1].read_tokens == 1000
    assert warnings[1].write_tokens == 9000


@respx.mock
def test_client_warn_on_cache_thrash_bool_logs_and_invalid_type_raises(caplog):
    with pytest.raises(TypeError, match="warn_on_cache_thrash"):
        TokenTrimmer(api_key="tt_test_x", base_url=GATEWAY, warn_on_cache_thrash="yes")  # type: ignore[arg-type]

    respx.post(f"{GATEWAY}/chat/completions").mock(
        return_value=httpx.Response(
            200,
            headers={
                "x-tokentrimmer-provider-cache-read-tokens": "200",
                "x-tokentrimmer-provider-cache-write-tokens": "5000",
                "x-tokentrimmer-provider-cache-status": "thrash",
            },
            json=COMPLETION_JSON,
        )
    )
    client = TokenTrimmer(
        api_key="tt_test_x",
        base_url=GATEWAY,
        warn_on_cache_thrash=True,
    )
    with caplog.at_level(logging.WARNING, logger="tokentrimmer.cache_health"):
        client.chat.completions.create(
            model="claude-sonnet-4-5",
            messages=[{"role": "user", "content": "hi"}],
        )
    assert any("Prompt cache thrashing detected" in rec.message for rec in caplog.records)


@respx.mock
def test_client_canonicalize_tools_opt_in_does_not_mutate_caller_input():
    route = respx.post(f"{GATEWAY}/chat/completions").mock(
        return_value=httpx.Response(200, json=COMPLETION_JSON)
    )
    client = TokenTrimmer(
        api_key="tt_test_x",
        base_url=GATEWAY,
        canonicalize_tools=True,
    )
    caller_tools = [
        {
            "type": "function",
            "function": {
                "parameters": {
                    "required": ["b", "a"],
                    "properties": {
                        "b": {"type": "string"},
                        "a": {"type": "number"},
                    },
                    "type": "object",
                },
                "name": "zebra_tool",
                "description": "Last alphabetically",
            },
        },
        {
            "type": "function",
            "function": {
                "name": "alpha_tool",
                "description": "First alphabetically",
                "parameters": {
                    "properties": {"z": {"type": "boolean"}, "a": {"type": "string"}},
                    "type": "object",
                },
            },
        },
    ]
    snapshot = json.dumps(caller_tools)

    client.chat.completions.create(
        model="claude-sonnet-4-5",
        messages=[{"role": "user", "content": "hi"}],
        tools=caller_tools,
    )

    assert json.dumps(caller_tools) == snapshot

    sent_body = json.loads(route.calls.last.request.content)
    assert [t["function"]["name"] for t in sent_body["tools"]] == [
        "alpha_tool",
        "zebra_tool",
    ]
    zebra_params = sent_body["tools"][1]["function"]["parameters"]
    assert list(zebra_params.keys()) == ["properties", "required", "type"]
    assert list(zebra_params["properties"].keys()) == ["a", "b"]
    assert zebra_params["required"] == ["b", "a"]
