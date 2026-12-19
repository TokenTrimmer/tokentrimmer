"""Tests for TokenTrimmer Python SDK prompt-cache health, thrash warning,
and deterministic tool-schema canonicalization helpers.
"""

from __future__ import annotations

import copy
import json
import logging
from types import MappingProxyType, SimpleNamespace

import httpx
import pytest
import respx

import tokentrimmer
from tokentrimmer import (
    CacheThrashWarning,
    GeminiCacheWarning,
    PreparedGeminiCache,
    ProviderCacheHealth,
    StreamCost,
    TokenTrimmer,
    TokenTrimmerMeta,
    canonicalize_tools,
    classify_provider_cache_status,
    extract_provider_cache_health,
    extract_provider_cache_health_from_usage,
    prepare_anthropic_cache,
    prepare_gemini_cache,
    prepare_openai_cache,
    provider_cache_health_from_stream,
    warn_on_cache_thrash,
    wrap_anthropic,
    wrap_gemini,
    wrap_openai,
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
        "AnthropicCacheTtl",
        "OpenAIPromptCacheRetention",
        "classify_provider_cache_status",
        "extract_provider_cache_health",
        "extract_provider_cache_health_from_usage",
        "provider_cache_health_from_stream",
        "warn_on_cache_thrash",
        "canonicalize_tools",
        "prepare_anthropic_cache",
        "prepare_openai_cache",
        "wrap_anthropic",
        "wrap_openai",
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


# --- prepare_anthropic_cache ------------------------------------------------


def test_prepare_anthropic_cache_canonicalizes_lifts_system_and_never_mutates():
    original = {
        "model": "claude-sonnet-4-6",
        "max_tokens": 1024,
        "system": "You are a deterministic assistant.",
        "tools": [
            {
                "name": "write_file",
                "description": "Write",
                "input_schema": {
                    "required": ["b", "a"],
                    "properties": {"b": {"type": "string"}, "a": {"type": "number"}},
                    "type": "object",
                },
            },
            {
                "name": "read_file",
                "description": "Read",
                "input_schema": {"properties": {"path": {"type": "string"}}, "type": "object"},
            },
        ],
        "messages": [{"role": "user", "content": "hi"}],
    }
    snapshot = copy.deepcopy(original)

    out_5m = prepare_anthropic_cache(original)
    assert original == snapshot
    assert out_5m is not original
    assert [t["name"] for t in out_5m["tools"]] == ["read_file", "write_file"]
    assert "cache_control" not in out_5m["tools"][0]
    assert out_5m["tools"][1]["cache_control"] == {"type": "ephemeral"}
    assert list(out_5m["tools"][1]["input_schema"].keys()) == ["properties", "required", "type"]
    assert out_5m["tools"][1]["input_schema"]["required"] == ["b", "a"]
    assert out_5m["system"] == [
        {
            "type": "text",
            "text": "You are a deterministic assistant.",
            "cache_control": {"type": "ephemeral"},
        }
    ]

    out_1h = prepare_anthropic_cache(original, ttl="1h")
    assert original == snapshot
    assert out_1h["tools"][1]["cache_control"] == {"type": "ephemeral", "ttl": "1h"}
    assert out_1h["system"][0]["cache_control"] == {"type": "ephemeral", "ttl": "1h"}


def test_prepare_anthropic_cache_preserves_trailing_tool_breakpoint_and_system_blocks():
    original = {
        "model": "claude-sonnet-4-6",
        "tools": [
            {"name": "write_file", "input_schema": {"type": "object"}},
            {
                "name": "read_file",
                "input_schema": {"type": "object"},
                "cache_control": {"type": "ephemeral", "ttl": "1h"},
            },
        ],
        "system": [
            {"type": "text", "text": "Part 1"},
            {"type": "text", "text": "Part 2"},
        ],
        "messages": [{"role": "user", "content": "hi"}],
    }
    snapshot = copy.deepcopy(original)
    out = prepare_anthropic_cache(original)
    assert original == snapshot
    assert [t["name"] for t in out["tools"]] == ["read_file", "write_file"]
    assert "cache_control" not in out["tools"][0]
    assert out["tools"][1]["cache_control"] == {"type": "ephemeral", "ttl": "1h"}
    assert "cache_control" not in out["system"][0]
    assert out["system"][1]["cache_control"] == {"type": "ephemeral"}

    empty_sys = prepare_anthropic_cache({"model": "claude-sonnet-4-6", "system": "", "messages": []})
    assert empty_sys["system"] == ""


def test_prepare_anthropic_cache_enforces_4_breakpoint_cap_and_monotonic_ttl():
    original = {
        "model": "claude-sonnet-4-6",
        "tools": [{"name": "t1", "input_schema": {"type": "object"}}],
        "system": "Static instructions",
        "messages": [
            {
                "role": "user",
                "content": [{"type": "text", "text": "m0", "cache_control": {"type": "ephemeral"}}],
            },
            {
                "role": "assistant",
                "content": [
                    {
                        "type": "text",
                        "text": "m1",
                        "cache_control": {"type": "ephemeral", "ttl": "1h"},
                    }
                ],
            },
            {
                "role": "user",
                "content": [
                    {
                        "type": "text",
                        "text": "m2",
                        "cache_control": {"type": "ephemeral", "ttl": "1h"},
                    }
                ],
            },
            {
                "role": "assistant",
                "content": [{"type": "text", "text": "m3", "cache_control": {"type": "ephemeral"}}],
            },
        ],
    }
    snapshot = copy.deepcopy(original)

    # 6 breakpoints: [tools[0] 5m, system[0] 5m, m0 5m, m1 1h, m2 1h, m3 5m]
    # Keep first 2 (tools[0], system[0]) and last 2 (m2, m3).
    # Monotonic TTL promotes tools[0] and system[0] to 1h because m2 is 1h; m3 stays 5m/default.
    out = prepare_anthropic_cache(original)
    assert original == snapshot
    assert out["tools"][0]["cache_control"] == {"type": "ephemeral", "ttl": "1h"}
    assert out["system"][0]["cache_control"] == {"type": "ephemeral", "ttl": "1h"}
    assert "cache_control" not in out["messages"][0]["content"][0]
    assert "cache_control" not in out["messages"][1]["content"][0]
    assert out["messages"][2]["content"][0]["cache_control"] == {"type": "ephemeral", "ttl": "1h"}
    assert out["messages"][3]["content"][0]["cache_control"] == {"type": "ephemeral"}


def test_prepare_anthropic_cache_volatile_warning_and_no_canonicalize():
    received: list[list[str]] = []
    prepare_anthropic_cache(
        {
            "model": "claude-sonnet-4-6",
            "system": (
                "Date 2026-12-18T10:00:00Z id=550e8400-e29b-41d4-a716-446655440000 "
                "current_time request_id session_id"
            ),
            "messages": [],
        },
        on_volatile_warning=received.append,
    )
    assert received == [["iso_date", "uuid", "current_time", "request_id", "session_id"]]

    clean: list[list[str]] = []
    out = prepare_anthropic_cache(
        {
            "model": "claude-sonnet-4-6",
            "system": [{"type": "text", "text": "Static deterministic system prompt."}],
            "tools": [
                {"name": "zeta", "input_schema": {"type": "object"}},
                {"name": "alpha", "input_schema": {"type": "object"}},
            ],
            "messages": [],
        },
        canonicalize_tools=False,
        on_volatile_warning=clean.append,
    )
    assert clean == []
    assert [t["name"] for t in out["tools"]] == ["zeta", "alpha"]
    assert out["tools"][1]["cache_control"] == {"type": "ephemeral"}


# --- prepare_openai_cache ---------------------------------------------------


def test_prepare_openai_cache_deterministic_cross_sdk_parity_and_non_mutation():
    turn1 = {
        "model": "gpt-4o",
        "messages": [
            {"role": "system", "content": "You are a helpful coding assistant."},
            {"role": "user", "content": "Turn 1"},
        ],
        "tools": [
            {"type": "function", "function": {"name": "zebra", "parameters": {"b": 2, "a": 1}}},
            {"type": "function", "function": {"name": "alpha", "parameters": {"type": "object"}}},
        ],
    }
    turn2 = {
        "model": "gpt-4o",
        "messages": [
            {"role": "system", "content": "You are a helpful coding assistant."},
            {"role": "user", "content": "Turn 1"},
            {"role": "assistant", "content": "Sure!"},
            {"role": "user", "content": "Turn 2 with completely different user content"},
        ],
        "tools": [
            {"type": "function", "function": {"name": "alpha", "parameters": {"type": "object"}}},
            {"type": "function", "function": {"name": "zebra", "parameters": {"a": 1, "b": 2}}},
        ],
    }
    snapshot = copy.deepcopy(turn1)

    out1 = prepare_openai_cache(turn1, namespace="Code Review", retention="24h")
    out2 = prepare_openai_cache(turn2, namespace="Code Review", retention="24h")

    assert turn1 == snapshot
    # Exact cross-language parity with sdk-typescript `prepareOpenAICache`.
    assert out1["prompt_cache_key"] == "tt-cache-code-review-d1e939dd5879"
    assert out2["prompt_cache_key"] == "tt-cache-code-review-d1e939dd5879"
    assert out1["prompt_cache_retention"] == "24h"
    assert [t["function"]["name"] for t in out1["tools"]] == ["alpha", "zebra"]


def test_prepare_openai_cache_respects_existing_key_and_replaces_blank():
    explicit = prepare_openai_cache(
        {
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hi"}],
            "prompt_cache_key": "caller-custom-key",
            "prompt_cache_retention": "in_memory",
        },
        namespace="ignored",
        retention="24h",
    )
    assert explicit["prompt_cache_key"] == "caller-custom-key"
    assert explicit["prompt_cache_retention"] == "in_memory"

    blank = prepare_openai_cache(
        MappingProxyType(
            {
                "model": "gpt-5.4",
                "instructions": "Be concise.",
                "input": [{"role": "user", "content": "hi"}],
                "prompt_cache_key": "   ",
            }
        )
    )
    assert blank["prompt_cache_key"].startswith("tt-cache-gpt-5-4-")
    assert len(blank["prompt_cache_key"].split("-")[-1]) == 12


def test_prepare_openai_cache_stream_options_auto_include_usage():
    chat_stream = MappingProxyType(
        {
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": True,
        }
    )
    out_chat = prepare_openai_cache(chat_stream)
    assert out_chat["stream_options"] == {"include_usage": True}

    existing_opts = MappingProxyType({"extra_flag": True})
    out_merged = prepare_openai_cache(
        {
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": True,
            "stream_options": existing_opts,
        }
    )
    assert out_merged["stream_options"] == {"extra_flag": True, "include_usage": True}
    assert dict(existing_opts) == {"extra_flag": True}

    out_opted_out = prepare_openai_cache(
        {
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": True,
            "stream_options": {"include_usage": False},
        }
    )
    assert out_opted_out["stream_options"] == {"include_usage": False}

    out_non_stream = prepare_openai_cache(
        {
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": False,
        }
    )
    assert "stream_options" not in out_non_stream

    out_responses = prepare_openai_cache(
        {
            "model": "gpt-5.4",
            "input": "hi",
            "stream": True,
        }
    )
    assert "stream_options" not in out_responses


# --- extract_provider_cache_health_from_usage -------------------------------


def test_extract_provider_cache_health_from_usage_native_shapes():
    # Anthropic dict
    anth_thrash = extract_provider_cache_health_from_usage(
        {
            "input_tokens": 150,
            "cache_read_input_tokens": 1000,
            "cache_creation_input_tokens": 9000,
            "output_tokens": 40,
        }
    )
    assert anth_thrash == ProviderCacheHealth(
        read_tokens=1000,
        write_tokens=9000,
        status="thrash",
        saved_usd=None,
        hit_ratio=pytest.approx(0.1),
        is_thrashing=True,
    )
    warnings: list[CacheThrashWarning] = []
    assert warn_on_cache_thrash(anth_thrash, on_warning=warnings.append) is not None
    assert len(warnings) == 1

    # Anthropic attribute object with cache_creation breakdown
    anth_obj = SimpleNamespace(
        input_tokens=100,
        cache_read_input_tokens=8000,
        cache_creation_input_tokens=None,
        cache_creation=SimpleNamespace(
            ephemeral_5m_input_tokens=1000,
            ephemeral_1h_input_tokens=1000,
        ),
    )
    assert extract_provider_cache_health_from_usage(anth_obj) == ProviderCacheHealth(
        read_tokens=8000,
        write_tokens=2000,
        status="hit-and-write",
        saved_usd=None,
        hit_ratio=pytest.approx(0.8),
        is_thrashing=False,
    )

    # OpenAI Chat Completions attribute object
    oai_chat = SimpleNamespace(
        prompt_tokens=10000,
        completion_tokens=120,
        prompt_tokens_details=SimpleNamespace(cached_tokens=7500),
    )
    assert extract_provider_cache_health_from_usage(oai_chat) == ProviderCacheHealth(
        read_tokens=7500,
        write_tokens=0,
        status="hit",
        saved_usd=None,
        hit_ratio=pytest.approx(0.75),
        is_thrashing=False,
    )

    # OpenAI Responses API attribute object
    oai_resp = SimpleNamespace(
        input_tokens=8000,
        output_tokens=200,
        input_tokens_details=SimpleNamespace(cached_tokens=6000),
    )
    assert extract_provider_cache_health_from_usage(oai_resp) == ProviderCacheHealth(
        read_tokens=6000,
        write_tokens=0,
        status="hit",
        saved_usd=None,
        hit_ratio=pytest.approx(0.75),
        is_thrashing=False,
    )

    # Unmeasured / None
    empty = ProviderCacheHealth(
        read_tokens=None,
        write_tokens=None,
        status=None,
        saved_usd=None,
        hit_ratio=None,
        is_thrashing=False,
    )
    assert extract_provider_cache_health_from_usage(None) == empty
    assert extract_provider_cache_health_from_usage({"input_tokens": 500, "output_tokens": 50}) == empty


def test_extract_provider_cache_health_from_usage_gemini_shapes():
    camel = extract_provider_cache_health_from_usage(
        {
            "promptTokenCount": 10000,
            "cachedContentTokenCount": 8000,
            "candidatesTokenCount": 150,
        }
    )
    assert camel == ProviderCacheHealth(
        read_tokens=8000,
        write_tokens=0,
        status="hit",
        saved_usd=None,
        hit_ratio=pytest.approx(0.8),
        is_thrashing=False,
    )

    snake_obj = SimpleNamespace(
        prompt_token_count=10000,
        cached_content_token_count=6000,
        candidates_token_count=100,
    )
    assert extract_provider_cache_health_from_usage(snake_obj) == ProviderCacheHealth(
        read_tokens=6000,
        write_tokens=0,
        status="hit",
        saved_usd=None,
        hit_ratio=pytest.approx(0.6),
        is_thrashing=False,
    )

    wrapped_camel = extract_provider_cache_health_from_usage(
        {"usageMetadata": {"promptTokenCount": 4000, "cachedContentTokenCount": 1000}}
    )
    assert wrapped_camel.read_tokens == 1000
    assert wrapped_camel.hit_ratio == pytest.approx(0.25)

    wrapped_snake = extract_provider_cache_health_from_usage(
        SimpleNamespace(
            usage_metadata=SimpleNamespace(prompt_token_count=4000, cached_content_token_count=0)
        )
    )
    assert wrapped_snake == ProviderCacheHealth(
        read_tokens=0,
        write_tokens=0,
        status=None,
        saved_usd=None,
        hit_ratio=pytest.approx(0.0),
        is_thrashing=False,
    )

    unmeasured = extract_provider_cache_health_from_usage(
        {"promptTokenCount": 5000, "candidatesTokenCount": 80}
    )
    assert unmeasured.read_tokens is None
    assert unmeasured.status is None


# --- wrap_anthropic & wrap_openai (sync + async) ----------------------------


def test_wrap_anthropic_sync_and_context_manager():
    seen_calls: list[dict] = []
    entered = []

    class FakeMessages:
        def count_tokens(self):
            return {"input_tokens": 42}

        def create(self, **kwargs):
            seen_calls.append(kwargs)
            if kwargs.get("stream"):
                return iter([{"type": "message_start"}])
            return SimpleNamespace(
                id="msg_sync_1",
                usage=SimpleNamespace(
                    input_tokens=100,
                    cache_read_input_tokens=500,
                    cache_creation_input_tokens=8000,
                    output_tokens=25,
                ),
            )

    class FakeAnthropic:
        api_key = "sk-ant-fake"

        def __init__(self):
            self.messages = FakeMessages()

        def __enter__(self):
            entered.append("enter")
            return self

        def __exit__(self, *_exc):
            entered.append("exit")
            return False

    health_events: list[ProviderCacheHealth] = []
    warnings: list[CacheThrashWarning] = []
    volatile_events: list[list[str]] = []

    with wrap_anthropic(
        FakeAnthropic(),
        ttl="1h",
        on_volatile_warning=volatile_events.append,
        warn_on_cache_thrash=warnings.append,
        on_cache_health=health_events.append,
        context="py-sync-claude",
    ) as client:
        res = client.messages.create(
            model="claude-sonnet-4-6",
            max_tokens=256,
            system="Date: 2026-12-18",
            tools=[
                {"name": "z_tool", "input_schema": {"type": "object"}},
                {"name": "a_tool", "input_schema": {"type": "object"}},
            ],
            messages=[{"role": "user", "content": "hi"}],
        )
        assert res.id == "msg_sync_1"
        assert [t["name"] for t in seen_calls[0]["tools"]] == ["a_tool", "z_tool"]
        assert seen_calls[0]["tools"][1]["cache_control"] == {"type": "ephemeral", "ttl": "1h"}
        assert volatile_events == [["iso_date"]]
        assert len(health_events) == 1
        assert health_events[0].status == "thrash"
        assert len(warnings) == 1
        assert "[TokenTrimmer:py-sync-claude]" in warnings[0].message

        # Stream lacking .usage safely no-ops
        stream = client.messages.create(
            model="claude-sonnet-4-6",
            max_tokens=64,
            messages=[{"role": "user", "content": "hi"}],
            stream=True,
        )
        assert list(stream) == [{"type": "message_start"}]
        assert len(health_events) == 1
        assert len(warnings) == 1

        # Passthrough of unrelated attributes/methods
        assert client.api_key == "sk-ant-fake"
        assert client.messages.count_tokens() == {"input_tokens": 42}

    assert entered == ["enter", "exit"]


@pytest.mark.asyncio
async def test_wrap_anthropic_async():
    seen_calls: list[dict] = []
    entered = []

    class FakeAsyncMessages:
        async def create(self, **kwargs):
            seen_calls.append(kwargs)
            return SimpleNamespace(
                id="msg_async_1",
                usage=SimpleNamespace(
                    input_tokens=50,
                    cache_read_input_tokens=9000,
                    cache_creation_input_tokens=0,
                ),
            )

    class FakeAsyncAnthropic:
        def __init__(self):
            self.messages = FakeAsyncMessages()

        async def __aenter__(self):
            entered.append("aenter")
            return self

        async def __aexit__(self, *_exc):
            entered.append("aexit")
            return False

    health_events: list[ProviderCacheHealth] = []
    warnings: list[CacheThrashWarning] = []

    async with wrap_anthropic(
        FakeAsyncAnthropic(),
        warn_on_cache_thrash=warnings.append,
        on_cache_health=health_events.append,
    ) as client:
        res = await client.messages.create(
            model="claude-sonnet-4-6",
            max_tokens=128,
            system="Static prompt",
            messages=[{"role": "user", "content": "hello"}],
        )
        assert res.id == "msg_async_1"

    assert entered == ["aenter", "aexit"]
    assert seen_calls[0]["system"][0]["cache_control"] == {"type": "ephemeral"}
    assert len(health_events) == 1
    assert health_events[0].status == "hit"
    assert warnings == []


def test_wrap_openai_sync_chat_and_responses():
    seen_chat: list[dict] = []
    seen_responses: list[dict] = []

    class FakeCompletions:
        def create(self, **kwargs):
            seen_chat.append(kwargs)
            return SimpleNamespace(
                id="chatcmpl-sync-1",
                usage=SimpleNamespace(
                    prompt_tokens=10000,
                    completion_tokens=50,
                    prompt_tokens_details=SimpleNamespace(cached_tokens=8000),
                ),
            )

    class FakeResponses:
        def create(self, **kwargs):
            seen_responses.append(kwargs)
            if kwargs.get("stream"):
                return iter([{"type": "response.output_text.delta"}])
            return SimpleNamespace(
                id="resp-sync-1",
                usage=SimpleNamespace(
                    input_tokens=8000,
                    output_tokens=100,
                    input_tokens_details=SimpleNamespace(cached_tokens=6000),
                ),
            )

    class FakeOpenAI:
        base_url = "https://api.openai.com/v1"

        def __init__(self):
            self.chat = SimpleNamespace(completions=FakeCompletions())
            self.responses = FakeResponses()
            self.embeddings = SimpleNamespace(create=lambda: {"data": []})

    health_events: list[ProviderCacheHealth] = []
    wrapped = wrap_openai(
        FakeOpenAI(),
        namespace="py-agent",
        retention="24h",
        on_cache_health=health_events.append,
    )

    chat_res = wrapped.chat.completions.create(
        model="gpt-4o",
        messages=[{"role": "system", "content": "Static"}, {"role": "user", "content": "hi"}],
        tools=[
            {"type": "function", "function": {"name": "b_tool", "parameters": {"type": "object"}}},
            {"type": "function", "function": {"name": "a_tool", "parameters": {"type": "object"}}},
        ],
    )
    assert chat_res.id == "chatcmpl-sync-1"
    assert seen_chat[0]["prompt_cache_key"].startswith("tt-cache-py-agent-")
    assert seen_chat[0]["prompt_cache_retention"] == "24h"
    assert [t["function"]["name"] for t in seen_chat[0]["tools"]] == ["a_tool", "b_tool"]
    assert len(health_events) == 1
    assert health_events[0].hit_ratio == pytest.approx(0.8)

    resp_res = wrapped.responses.create(
        model="gpt-5.4",
        instructions="Static instructions",
        input="hello",
    )
    assert resp_res.id == "resp-sync-1"
    assert seen_responses[0]["prompt_cache_key"].startswith("tt-cache-py-agent-")
    assert seen_responses[0]["prompt_cache_retention"] == "24h"
    assert len(health_events) == 2
    assert health_events[1].hit_ratio == pytest.approx(0.75)

    # Stream safely no-ops
    stream = wrapped.responses.create(model="gpt-5.4", input="hi", stream=True)
    assert list(stream) == [{"type": "response.output_text.delta"}]
    assert len(health_events) == 2

    # Unrelated properties/methods preserved
    assert wrapped.base_url == "https://api.openai.com/v1"
    assert wrapped.embeddings.create() == {"data": []}


@pytest.mark.asyncio
async def test_wrap_openai_async_chat_and_responses():
    seen_chat: list[dict] = []
    seen_responses: list[dict] = []

    class FakeAsyncCompletions:
        async def create(self, **kwargs):
            seen_chat.append(kwargs)
            return SimpleNamespace(
                id="chatcmpl-async-1",
                usage=SimpleNamespace(
                    prompt_tokens=4000,
                    prompt_tokens_details=SimpleNamespace(cached_tokens=3000),
                ),
            )

    class FakeAsyncResponses:
        async def create(self, **kwargs):
            seen_responses.append(kwargs)
            return SimpleNamespace(
                id="resp-async-1",
                usage=SimpleNamespace(
                    input_tokens=4000,
                    input_tokens_details=SimpleNamespace(cached_tokens=2000),
                ),
            )

    class FakeAsyncOpenAI:
        def __init__(self):
            self.chat = SimpleNamespace(completions=FakeAsyncCompletions())
            self.responses = FakeAsyncResponses()

    health_events: list[ProviderCacheHealth] = []
    wrapped = wrap_openai(
        FakeAsyncOpenAI(),
        namespace="py-async",
        retention="in_memory",
        on_cache_health=health_events.append,
    )

    c = await wrapped.chat.completions.create(
        model="gpt-4o",
        messages=[{"role": "developer", "content": "Dev prompt"}, {"role": "user", "content": "hi"}],
    )
    r = await wrapped.responses.create(
        model="gpt-5.4",
        instructions="Resp instructions",
        input="hi",
    )
    assert c.id == "chatcmpl-async-1"
    assert r.id == "resp-async-1"
    assert seen_chat[0]["prompt_cache_key"].startswith("tt-cache-py-async-")
    assert seen_chat[0]["prompt_cache_retention"] == "in_memory"
    assert seen_responses[0]["prompt_cache_key"].startswith("tt-cache-py-async-")
    assert seen_responses[0]["prompt_cache_retention"] == "in_memory"
    assert [h.hit_ratio for h in health_events] == [pytest.approx(0.75), pytest.approx(0.5)]


def test_wrap_openai_sync_streaming_chat_and_responses_and_pydantic_like():
    seen_chat: list[dict] = []
    seen_responses: list[dict] = []

    chat_chunk_1 = SimpleNamespace(
        id="chatcmpl-s1",
        choices=[SimpleNamespace(delta=SimpleNamespace(content="Hello"))],
        usage=None,
    )
    chat_chunk_2 = SimpleNamespace(
        id="chatcmpl-s1",
        choices=[],
        usage=SimpleNamespace(
            prompt_tokens=10000,
            completion_tokens=40,
            prompt_tokens_details=SimpleNamespace(cached_tokens=7500),
        ),
    )
    resp_ev_1 = SimpleNamespace(type="response.created")
    resp_ev_2 = SimpleNamespace(type="response.output_text.delta", delta="Hi")
    resp_ev_3 = SimpleNamespace(
        type="response.completed",
        response=SimpleNamespace(
            id="resp-s1",
            usage=SimpleNamespace(
                input_tokens=8000,
                output_tokens=30,
                input_tokens_details=SimpleNamespace(cached_tokens=6000),
            ),
        ),
    )

    class PydanticLikeCompletion:
        model_fields = {"id": None, "usage": None}

        def __init__(self):
            self.id = "chatcmpl-pydantic"
            self.usage = SimpleNamespace(
                prompt_tokens=2000,
                prompt_tokens_details=SimpleNamespace(cached_tokens=1500),
            )

        def __iter__(self):
            yield ("id", self.id)
            yield ("usage", self.usage)

        def model_dump(self):
            return {"id": self.id}

    class FakeSyncStream:
        def __init__(self, items):
            self._items = iter(items)
            self.closed = False

        def __iter__(self):
            return self

        def __next__(self):
            return next(self._items)

        def __enter__(self):
            return self

        def __exit__(self, *_exc):
            self.closed = True
            return False

    class FakeCompletions:
        def create(self, **kwargs):
            seen_chat.append(kwargs)
            if kwargs.get("stream"):
                return FakeSyncStream([chat_chunk_1, chat_chunk_2])
            return PydanticLikeCompletion()

    class FakeResponses:
        def create(self, **kwargs):
            seen_responses.append(kwargs)
            return FakeSyncStream([resp_ev_1, resp_ev_2, resp_ev_3])

    fake_client = SimpleNamespace(
        chat=SimpleNamespace(completions=FakeCompletions()),
        responses=FakeResponses(),
    )

    health_events: list[ProviderCacheHealth] = []
    wrapped = wrap_openai(
        fake_client,
        namespace="py-stream",
        on_cache_health=health_events.append,
    )

    # 1. Pydantic-like non-streaming model (defines __iter__) must NOT be wrapped as a stream.
    non_stream = wrapped.chat.completions.create(
        model="gpt-4o",
        messages=[{"role": "user", "content": "hi"}],
    )
    assert isinstance(non_stream, PydanticLikeCompletion)
    assert len(health_events) == 1
    assert health_events[0].hit_ratio == pytest.approx(0.75)

    # 2. Streaming chat.completions sets stream_options.include_usage=True and supports `with`.
    with wrapped.chat.completions.create(
        model="gpt-4o",
        messages=[{"role": "user", "content": "hi"}],
        stream=True,
    ) as stream:
        assert seen_chat[1]["stream_options"] == {"include_usage": True}
        assert len(health_events) == 1
        chunks = list(stream)
    assert chunks == [chat_chunk_1, chat_chunk_2]
    assert chunks[0] is chat_chunk_1
    assert chunks[1] is chat_chunk_2
    assert len(health_events) == 2
    assert health_events[1].read_tokens == 7500
    assert health_events[1].hit_ratio == pytest.approx(0.75)

    # 3. Explicit stream_options.include_usage=False is preserved.
    s_opt_out = wrapped.chat.completions.create(
        model="gpt-4o",
        messages=[{"role": "user", "content": "hi"}],
        stream=True,
        stream_options={"include_usage": False},
    )
    assert seen_chat[2]["stream_options"] == {"include_usage": False}
    list(s_opt_out)
    assert len(health_events) == 3

    # 4. Streaming responses.create inspects response.completed without injecting stream_options.
    resp_stream = wrapped.responses.create(
        model="gpt-5.4",
        input="hello",
        stream=True,
    )
    assert "stream_options" not in seen_responses[0]
    events = list(resp_stream)
    assert events == [resp_ev_1, resp_ev_2, resp_ev_3]
    assert events[2] is resp_ev_3
    assert len(health_events) == 4
    assert health_events[3].read_tokens == 6000
    assert health_events[3].hit_ratio == pytest.approx(0.75)


@pytest.mark.asyncio
async def test_wrap_openai_async_streaming():
    seen_chat: list[dict] = []
    chat_chunk_1 = SimpleNamespace(choices=[SimpleNamespace(delta=SimpleNamespace(content="A"))])
    chat_chunk_2 = SimpleNamespace(
        choices=[],
        usage=SimpleNamespace(
            prompt_tokens=4000,
            prompt_tokens_details=SimpleNamespace(cached_tokens=3000),
        ),
    )

    class FakeAsyncStream:
        def __init__(self, items):
            self._items = list(items)
            self._idx = 0

        def __aiter__(self):
            return self

        async def __anext__(self):
            if self._idx >= len(self._items):
                raise StopAsyncIteration
            item = self._items[self._idx]
            self._idx += 1
            return item

        async def __aenter__(self):
            return self

        async def __aexit__(self, *_exc):
            return False

    class FakeAsyncCompletions:
        async def create(self, **kwargs):
            seen_chat.append(kwargs)
            return FakeAsyncStream([chat_chunk_1, chat_chunk_2])

    class FakeAsyncResponses:
        async def create(self, **kwargs):
            return FakeAsyncStream(
                [
                    {
                        "type": "response.completed",
                        "response": {
                            "usage": {
                                "input_tokens": 5000,
                                "input_tokens_details": {"cached_tokens": 2500},
                            }
                        },
                    }
                ]
            )

    fake = SimpleNamespace(
        chat=SimpleNamespace(completions=FakeAsyncCompletions()),
        responses=FakeAsyncResponses(),
    )
    health_events: list[ProviderCacheHealth] = []
    wrapped = wrap_openai(fake, on_cache_health=health_events.append)

    async with await wrapped.chat.completions.create(
        model="gpt-4o",
        messages=[{"role": "user", "content": "hi"}],
        stream=True,
    ) as stream:
        assert seen_chat[0]["stream_options"] == {"include_usage": True}
        out = [c async for c in stream]
    assert out == [chat_chunk_1, chat_chunk_2]
    assert out[0] is chat_chunk_1
    assert len(health_events) == 1
    assert health_events[0].hit_ratio == pytest.approx(0.75)

    r_stream = await wrapped.responses.create(model="gpt-5.4", input="hi", stream=True)
    r_events = [e async for e in r_stream]
    assert len(r_events) == 1
    assert len(health_events) == 2
    assert health_events[1].hit_ratio == pytest.approx(0.5)


def test_wrap_anthropic_sync_streaming_create_and_stream_manager():
    seen_stream_kwargs: list[dict] = []

    start_ev = SimpleNamespace(
        type="message_start",
        message=SimpleNamespace(
            id="msg_s1",
            usage=SimpleNamespace(
                input_tokens=120,
                cache_read_input_tokens=400,
                cache_creation_input_tokens=9000,
                output_tokens=1,
            ),
        ),
    )
    delta_ev = SimpleNamespace(
        type="message_delta",
        usage=SimpleNamespace(
            output_tokens=45,
            cache_read_input_tokens=None,
            cache_creation_input_tokens=None,
        ),
    )
    stop_ev = SimpleNamespace(type="message_stop")

    gw_start = {"type": "message_start", "message": {"usage": {"input_tokens": 0, "output_tokens": 0}}}
    gw_delta = {
        "type": "message_delta",
        "usage": {
            "input_tokens": 100,
            "output_tokens": 20,
            "cache_read_input_tokens": 8000,
            "cache_creation_input_tokens": 0,
        },
    }

    final_msg = SimpleNamespace(
        id="msg_final",
        usage=SimpleNamespace(
            input_tokens=50,
            cache_read_input_tokens=300,
            cache_creation_input_tokens=7000,
            output_tokens=30,
        ),
    )

    class FakeMessageStream:
        def __iter__(self):
            return iter([start_ev, delta_ev, stop_ev])

        def get_final_message(self):
            return final_msg

    class FakeMessageStreamManager:
        def __enter__(self):
            return FakeMessageStream()

        def __exit__(self, *_exc):
            return False

    calls = 0

    class FakeMessages:
        def create(self, **kwargs):
            nonlocal calls
            calls += 1
            if calls == 1:
                return iter([start_ev, delta_ev, stop_ev])
            return iter([gw_start, gw_delta, {"type": "message_stop"}])

        def stream(self, **kwargs):
            seen_stream_kwargs.append(kwargs)
            return FakeMessageStreamManager()

    health_events: list[ProviderCacheHealth] = []
    warnings: list[CacheThrashWarning] = []
    wrapped = wrap_anthropic(
        SimpleNamespace(messages=FakeMessages()),
        on_cache_health=health_events.append,
        warn_on_cache_thrash=warnings.append,
        context="py-anth-stream",
    )

    # 1. messages.create(stream=True) native Anthropic thrash
    s1 = wrapped.messages.create(
        model="claude-sonnet-4-6",
        max_tokens=128,
        messages=[{"role": "user", "content": "hi"}],
        stream=True,
    )
    evs1 = list(s1)
    assert evs1 == [start_ev, delta_ev, stop_ev]
    assert evs1[0] is start_ev
    assert len(health_events) == 1
    assert health_events[0].read_tokens == 400
    assert health_events[0].write_tokens == 9000
    assert health_events[0].status == "thrash"
    assert len(warnings) == 1

    # 2. messages.create(stream=True) Gateway-style message_delta counts
    s2 = wrapped.messages.create(
        model="claude-sonnet-4-6",
        max_tokens=128,
        messages=[{"role": "user", "content": "hi"}],
        stream=True,
    )
    list(s2)
    assert len(health_events) == 2
    assert health_events[1].read_tokens == 8000
    assert health_events[1].status == "hit"
    assert len(warnings) == 1

    # 3. messages.stream(...) with iteration + get_final_message() -> emits ONCE
    with wrapped.messages.stream(
        model="claude-sonnet-4-6",
        max_tokens=128,
        system="Static sys",
        messages=[{"role": "user", "content": "hi"}],
    ) as ms:
        assert seen_stream_kwargs[0]["system"][0]["cache_control"] == {"type": "ephemeral"}
        assert list(ms) == [start_ev, delta_ev, stop_ev]
        assert ms.get_final_message() is final_msg
    assert len(health_events) == 3
    assert len(warnings) == 2

    # 4. messages.stream(...) with ONLY get_final_message() -> emits ONCE
    with wrapped.messages.stream(
        model="claude-sonnet-4-6",
        max_tokens=128,
        messages=[{"role": "user", "content": "hi"}],
    ) as ms2:
        assert ms2.get_final_message() is final_msg
    assert len(health_events) == 4
    assert health_events[3].read_tokens == 300
    assert health_events[3].write_tokens == 7000
    assert len(warnings) == 3

    # 5. Client without messages.stream preserves hasattr(..., "stream") == False
    minimal = wrap_anthropic(SimpleNamespace(messages=SimpleNamespace(create=lambda **kw: None)))
    assert not hasattr(minimal.messages, "stream")


@pytest.mark.asyncio
async def test_wrap_anthropic_async_stream_manager():
    start_ev = SimpleNamespace(
        type="message_start",
        message=SimpleNamespace(
            usage=SimpleNamespace(
                input_tokens=100,
                cache_read_input_tokens=500,
                cache_creation_input_tokens=6000,
            )
        ),
    )
    final_msg = SimpleNamespace(
        id="msg_async_final",
        usage=SimpleNamespace(
            input_tokens=100,
            cache_read_input_tokens=500,
            cache_creation_input_tokens=6000,
        ),
    )

    class FakeAsyncMessageStream:
        def __aiter__(self):
            async def _gen():
                yield start_ev

            return _gen()

        async def get_final_message(self):
            return final_msg

    class FakeAsyncStreamManager:
        async def __aenter__(self):
            return FakeAsyncMessageStream()

        async def __aexit__(self, *_exc):
            return False

    fake = SimpleNamespace(messages=SimpleNamespace(stream=lambda **kw: FakeAsyncStreamManager()))
    health_events: list[ProviderCacheHealth] = []
    warnings: list[CacheThrashWarning] = []
    wrapped = wrap_anthropic(
        fake,
        on_cache_health=health_events.append,
        warn_on_cache_thrash=warnings.append,
    )

    async with wrapped.messages.stream(
        model="claude-sonnet-4-6",
        max_tokens=128,
        messages=[{"role": "user", "content": "hi"}],
    ) as stream:
        got = [ev async for ev in stream]
        assert got == [start_ev]
        assert await stream.get_final_message() is final_msg
    assert len(health_events) == 1
    assert health_events[0].status == "thrash"
    assert len(warnings) == 1


@pytest.mark.asyncio
async def test_wrap_gemini_sync_and_async_aio():
    assert tokentrimmer.wrap_gemini is wrap_gemini

    sync_resp = SimpleNamespace(
        text="Done",
        usage_metadata=SimpleNamespace(
            prompt_token_count=5000,
            cached_content_token_count=4000,
            candidates_token_count=50,
        ),
    )
    chunk_1 = SimpleNamespace(
        text="Hello ",
        usage_metadata=SimpleNamespace(
            prompt_token_count=10000,
            cached_content_token_count=8000,
            candidates_token_count=10,
        ),
    )
    chunk_2 = SimpleNamespace(
        text="Gemini",
        usage_metadata=SimpleNamespace(
            prompt_token_count=10000,
            cached_content_token_count=8000,
            candidates_token_count=25,
        ),
    )

    class FakeGeminiModels:
        def count_tokens(self):
            return {"total_tokens": 123}

        def generate_content(self, *, model, contents):
            if contents == "no-meta":
                return SimpleNamespace(text="plain")
            return sync_resp

        def generate_content_stream(self, *, model, contents):
            return iter([chunk_1, chunk_2])

    class FakeGeminiAsyncModels:
        async def generate_content(self, *, model, contents):
            return SimpleNamespace(
                text="Async done",
                usage_metadata=SimpleNamespace(
                    prompt_token_count=4000,
                    cached_content_token_count=2000,
                    candidates_token_count=20,
                ),
            )

        async def generate_content_stream(self, *, model, contents):
            async def _gen():
                yield chunk_1
                yield chunk_2

            return _gen()

    fake_gemini = SimpleNamespace(
        api_key="AIza-fake",
        models=FakeGeminiModels(),
        aio=SimpleNamespace(models=FakeGeminiAsyncModels()),
    )

    health_events: list[ProviderCacheHealth] = []
    warnings: list[CacheThrashWarning] = []
    wrapped = wrap_gemini(
        fake_gemini,
        on_cache_health=health_events.append,
        warn_on_cache_thrash=warnings.append,
    )

    # 1. Sync generate_content
    res = wrapped.models.generate_content(model="gemini-2.5-flash", contents="hello")
    assert res is sync_resp
    assert len(health_events) == 1
    assert health_events[0] == ProviderCacheHealth(
        read_tokens=4000,
        write_tokens=0,
        status="hit",
        saved_usd=None,
        hit_ratio=pytest.approx(0.8),
        is_thrashing=False,
    )

    # 2. Missing usage_metadata safely no-ops
    plain = wrapped.models.generate_content(model="gemini-2.5-flash", contents="no-meta")
    assert plain.text == "plain"
    assert len(health_events) == 1

    # 3. Sync generate_content_stream emits health ONCE on completion and yields unmodified chunks
    stream = wrapped.models.generate_content_stream(model="gemini-2.5-flash", contents="stream")
    assert len(health_events) == 1
    chunks = list(stream)
    assert chunks == [chunk_1, chunk_2]
    assert chunks[0] is chunk_1
    assert chunks[1] is chunk_2
    assert len(health_events) == 2
    assert health_events[1].read_tokens == 8000
    assert health_events[1].hit_ratio == pytest.approx(0.8)

    # 4. Async aio.models.generate_content & generate_content_stream
    async_res = await wrapped.aio.models.generate_content(model="gemini-2.5-flash", contents="hi")
    assert async_res.text == "Async done"
    assert len(health_events) == 3
    assert health_events[2].hit_ratio == pytest.approx(0.5)

    async_stream = await wrapped.aio.models.generate_content_stream(
        model="gemini-2.5-flash", contents="stream"
    )
    async_chunks = [c async for c in async_stream]
    assert async_chunks == [chunk_1, chunk_2]
    assert async_chunks[0] is chunk_1
    assert len(health_events) == 4
    assert health_events[3].read_tokens == 8000

    # 5. Unrelated attributes/methods preserved transparently
    assert wrapped.api_key == "AIza-fake"
    assert wrapped.models.count_tokens() == {"total_tokens": 123}
    assert warnings == []


def test_prepare_gemini_cache_parity_and_non_mutation():
    assert tokentrimmer.prepare_gemini_cache is prepare_gemini_cache

    original = {
        "model": "gemini-2.5-flash",
        "systemInstruction": "Static system instructions for repository analysis.",
        "tools": [
            {"googleSearch": {}},
            {
                "functionDeclarations": [
                    {
                        "name": "zeta",
                        "description": "Zeta tool",
                        "parameters": {
                            "type": "OBJECT",
                            "required": ["z_arg", "a_arg"],
                            "properties": {
                                "z_arg": {"type": "STRING"},
                                "a_arg": {"type": "NUMBER", "enum": [3, 1, 2]},
                            },
                        },
                    },
                    {
                        "name": "alpha",
                        "description": "Alpha tool",
                    },
                ]
            },
        ],
        "contents": [{"role": "user", "parts": [{"text": "Hello"}]}],
    }
    snapshot = copy.deepcopy(original)

    prepared = prepare_gemini_cache(original)
    assert isinstance(prepared, PreparedGeminiCache)
    assert original == snapshot
    assert prepared.warnings == []
    assert prepared.volatile_markers == []
    assert prepared.cached_content is None

    # Exact byte-for-byte parity with TypeScript prepareGeminiCache!
    expected_tools_json = (
        '[{"functionDeclarations":[{"description":"Alpha tool","name":"alpha"},'
        '{"description":"Zeta tool","name":"zeta","parameters":{"properties":'
        '{"a_arg":{"enum":[3,1,2],"type":"NUMBER"},"z_arg":{"type":"STRING"}},'
        '"required":["z_arg","a_arg"],"type":"OBJECT"}}]},{"googleSearch":{}}]'
    )
    actual_tools_json = json.dumps(
        prepared.payload["tools"], separators=(",", ":"), ensure_ascii=False
    )
    assert actual_tools_json == expected_tools_json


def test_prepare_gemini_cache_volatile_warnings_and_cached_content_ttl_guards():
    callbacks: list[list[str]] = []
    volatile = prepare_gemini_cache(
        {
            "model": "gemini-2.5-flash",
            "system_instruction": {
                "role": "user",
                "parts": [
                    {"text": "Static rules."},
                    {
                        "text": (
                            "Generated 2026-12-18T14:22:01Z trace "
                            "550e8400-e29b-41d4-a716-446655440000 session_id=s1"
                        )
                    },
                ],
            },
        },
        on_volatile_warning=callbacks.append,
    )
    assert volatile.volatile_markers == ["iso_date", "uuid", "session_id"]
    assert callbacks == [["iso_date", "uuid", "session_id"]]
    assert len(volatile.warnings) == 1
    assert isinstance(volatile.warnings[0], GeminiCacheWarning)
    assert volatile.warnings[0].code == "volatile_system_instruction"
    assert volatile.warnings[0].markers == ("iso_date", "uuid", "session_id")

    base = {
        "model": "gemini-2.5-flash",
        "systemInstruction": "You are a deterministic code reviewer.",
        "tools": [
            {
                "functionDeclarations": [
                    {"name": "b_tool", "description": "B"},
                    {"name": "a_tool", "description": "A"},
                ]
            }
        ],
        "contents": "Shared codebase context",
    }

    # 1. Default TTL ("3600s") when build_cached_content=True and ttl omitted
    defaulted = prepare_gemini_cache(base, build_cached_content=True)
    expected_cached_json = (
        '{"contents":[{"parts":[{"text":"Shared codebase context"}],"role":"user"}],'
        '"model":"gemini-2.5-flash",'
        '"systemInstruction":{"parts":[{"text":"You are a deterministic code reviewer."}]},'
        '"tools":[{"functionDeclarations":[{"description":"A","name":"a_tool"},{"description":"B","name":"b_tool"}]}],'
        '"ttl":"3600s"}'
    )
    assert (
        json.dumps(defaulted.cached_content, separators=(",", ":"), ensure_ascii=False)
        == expected_cached_json
    )
    assert [w.code for w in defaulted.warnings] == ["ttl_defaulted"]
    assert defaulted.warnings[0].applied_ttl == "3600s"

    # 2. Valid explicit TTL ("2h" -> "7200s")
    explicit = prepare_gemini_cache(
        base, build_cached_content=True, ttl="2h", display_name="repo-context-v1"
    )
    assert explicit.cached_content is not None
    assert explicit.cached_content["ttl"] == "7200s"
    assert explicit.cached_content["displayName"] == "repo-context-v1"
    assert explicit.warnings == []

    # 3. TTL exceeding 24h ("48h") -> clamped to "86400s" with warning
    clamped = prepare_gemini_cache(base, ttl="48h")
    assert clamped.cached_content is not None
    assert clamped.cached_content["ttl"] == "86400s"
    assert len(clamped.warnings) == 1
    assert clamped.warnings[0].code == "ttl_clamped_max_24h"
    assert clamped.warnings[0].original_ttl == "48h"
    assert clamped.warnings[0].applied_ttl == "86400s"

    # 4. Invalid / non-positive TTL -> defaulted to "3600s" with warning
    invalid = prepare_gemini_cache(base, build_cached_content=True, ttl=-5)
    assert invalid.cached_content is not None
    assert invalid.cached_content["ttl"] == "3600s"
    assert invalid.warnings[0].code == "ttl_invalid_defaulted"


@pytest.mark.asyncio
async def test_wrap_gemini_canonicalizes_tools_warns_volatile_and_does_not_mutate():
    seen_sync: list[dict] = []
    seen_async: list[dict] = []

    class FakeSyncModels:
        def generate_content(self, **kwargs):
            seen_sync.append(kwargs)
            return SimpleNamespace(
                text="ok",
                usage_metadata=SimpleNamespace(
                    prompt_token_count=4000, cached_content_token_count=3000
                ),
            )

        def generate_content_stream(self, **kwargs):
            seen_sync.append(kwargs)
            return iter(
                [
                    SimpleNamespace(
                        text="chunk",
                        usage_metadata=SimpleNamespace(
                            prompt_token_count=4000, cached_content_token_count=3000
                        ),
                    )
                ]
            )

    class FakeAsyncModels:
        async def generate_content(self, **kwargs):
            seen_async.append(kwargs)
            return SimpleNamespace(
                text="ok",
                usage_metadata=SimpleNamespace(
                    prompt_token_count=4000, cached_content_token_count=3000
                ),
            )

    fake_client = SimpleNamespace(
        models=FakeSyncModels(),
        aio=SimpleNamespace(models=FakeAsyncModels()),
    )

    volatile_events: list[list[str]] = []
    wrapped = wrap_gemini(fake_client, on_volatile_warning=volatile_events.append)

    caller_config = {
        "system_instruction": "Rules for today 2026-12-18 request_id=abc",
        "tools": [
            {"googleSearch": {}},
            {
                "function_declarations": [
                    {
                        "name": "zeta_fn",
                        "parameters": {
                            "type": "OBJECT",
                            "properties": {"z": {"type": "STRING"}, "a": {"type": "NUMBER"}},
                        },
                    },
                    {"name": "alpha_fn", "description": "Alpha"},
                ]
            },
        ],
    }
    config_snapshot = copy.deepcopy(caller_config)

    wrapped.models.generate_content(
        model="gemini-2.5-flash", contents="hello", config=caller_config
    )
    assert caller_config == config_snapshot
    assert volatile_events == [["iso_date", "request_id"]]
    sent_tools = seen_sync[0]["config"]["tools"]
    assert list(sent_tools[0].keys()) == ["function_declarations"]
    assert [d["name"] for d in sent_tools[0]["function_declarations"]] == ["alpha_fn", "zeta_fn"]
    assert list(sent_tools[0]["function_declarations"][1]["parameters"]["properties"].keys()) == [
        "a",
        "z",
    ]

    # Async aio path also canonicalizes without mutation
    await wrapped.aio.models.generate_content(
        model="gemini-2.5-flash", contents="hello", config=caller_config
    )
    assert [
        d["name"] for d in seen_async[0]["config"]["tools"][0]["function_declarations"]
    ] == ["alpha_fn", "zeta_fn"]

    # Opting out with canonicalize_tools=False preserves caller tool order
    seen_opt_out: list[dict] = []
    opt_out = wrap_gemini(
        SimpleNamespace(
            models=SimpleNamespace(
                generate_content=lambda **kw: (seen_opt_out.append(kw), SimpleNamespace(text="ok"))[1]
            )
        ),
        canonicalize_tools=False,
    )
    opt_out.models.generate_content(
        model="gemini-2.5-flash", contents="hello", config=caller_config
    )
    assert list(seen_opt_out[0]["config"]["tools"][0].keys()) == ["googleSearch"]

    # Mixed callable / non-mapping tools in Python google-genai never crash
    def my_tool(x: int) -> int:
        return x

    wrapped.models.generate_content(
        model="gemini-2.5-flash",
        contents="hi",
        config={"tools": [my_tool]},
    )
    assert seen_sync[-1]["config"]["tools"] == [my_tool]
