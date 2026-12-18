"""Unit tests for refresh_models pure logic (no network). Run: python3 scripts/test_refresh_models.py"""
import sys
import tomllib
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from refresh_models import (  # noqa: E402
    Drift,
    apply_window_fixes,
    detect_window_drift,
    discover_new_models,
    format_discovery_markdown,
    slug_for,
)


class TestSlug(unittest.TestCase):
    def test_openrouter_rows_map_to_themselves(self):
        self.assertEqual(
            slug_for("openrouter", "anthropic/claude-sonnet-4-6"),
            "anthropic/claude-sonnet-4-6",
        )

    def test_native_uses_slug_map(self):
        self.assertEqual(slug_for("openai", "gpt-4o"), "openai/gpt-4o")
        self.assertEqual(slug_for("anthropic", "claude-opus-5-5"), "anthropic/claude-opus-5.5")
        self.assertEqual(slug_for("mistral", "mistral-large-4-0"), "mistralai/mistral-large-4-0")

    def test_unmapped_is_none(self):
        self.assertIsNone(slug_for("groq", "mixtral-8x7b-32768"))


class TestDetect(unittest.TestCase):
    def test_detects_only_changed_known_models(self):
        rows = [
            {"provider": "openai", "model": "gpt-4o", "max_input_tokens": 128000},
            {"provider": "anthropic", "model": "claude-haiku-4-5", "max_input_tokens": 200000},
            {"provider": "groq", "model": "mixtral-8x7b-32768", "max_input_tokens": 32768},
        ]
        ctx = {"openai/gpt-4o": 130000, "anthropic/claude-haiku-4.5": 200000}
        drift = detect_window_drift(rows, ctx)
        self.assertEqual(drift, [Drift("openai", "gpt-4o", 128000, 130000)])

    def test_missing_from_source_is_not_drift(self):
        rows = [{"provider": "openai", "model": "gpt-4o", "max_input_tokens": 128000}]
        self.assertEqual(detect_window_drift(rows, {}), [])


class TestApply(unittest.TestCase):
    SAMPLE = (
        "# header comment\n\n"
        '[[model]]\nprovider = "openai"\nmodel = "gpt-4o"\n'
        'max_input_tokens = 128000\nmax_output_tokens = 16000\ncapabilities = ["text"]\n\n'
        '[[model]]\nprovider = "openai"\nmodel = "gpt-4o-mini"\n'
        'max_input_tokens = 128000\nmax_output_tokens = 16000\ncapabilities = ["text"]\n'
    )

    def test_rewrites_only_the_target_block_and_preserves_rest(self):
        out = apply_window_fixes(self.SAMPLE, [Drift("openai", "gpt-4o", 128000, 130000)])
        self.assertIn("max_input_tokens = 130000", out)
        self.assertEqual(out.count("max_input_tokens = 128000"), 1)  # only gpt-4o-mini left
        self.assertIn("# header comment", out)  # comments preserved
        parsed = tomllib.loads(out)
        self.assertEqual(parsed["model"][0]["max_input_tokens"], 130000)
        self.assertEqual(parsed["model"][1]["max_input_tokens"], 128000)

    def test_missing_block_raises(self):
        # A fix for a (provider, model) not present must fail loud, not no-op.
        with self.assertRaises(ValueError):
            apply_window_fixes(self.SAMPLE, [Drift("nope", "nope", 1, 2)])


class TestDiscoverNew(unittest.TestCase):
    def test_discovers_only_unseen_flagship_non_variant_chat_models(self):
        rows = [
            {"provider": "anthropic", "model": "claude-opus-5-5"},
            {"provider": "openrouter", "model": "qwen/qwen4-max"},
            {"provider": "openai", "model": "gpt-6.3-astra"},
        ]
        live = [
            # Already present via normalized first-party short id (dot vs dash)
            {
                "id": "anthropic/claude-opus-5.5",
                "created": 1796000000,
                "context_length": 1000000,
                "pricing": {"prompt": "0.000004", "completion": "0.00002"},
                "architecture": {"output_modalities": ["text"]},
            },
            # Already present verbatim as openrouter slug
            {
                "id": "qwen/qwen4-max",
                "created": 1796000000,
                "context_length": 1000000,
                "pricing": {"prompt": "0.000001425", "completion": "0.000004275"},
                "architecture": {"output_modalities": ["text"]},
            },
            # Variant suffixes must be ignored
            {
                "id": "openai/gpt-7-nova:free",
                "created": 1797000000,
                "context_length": 1050000,
                "pricing": {"prompt": "0", "completion": "0"},
            },
            {
                "id": "openai/gpt-7-nova:batch",
                "created": 1797000000,
                "context_length": 1050000,
                "pricing": {"prompt": "0.000002", "completion": "0.00001"},
            },
            # Non-chat / audio / image / embed / guard / realtime must be ignored
            {
                "id": "openai/gpt-realtime-2",
                "created": 1797000000,
                "context_length": 128000,
                "pricing": {"prompt": "0.000005", "completion": "0.00002"},
            },
            {
                "id": "google/gemini-embed-4",
                "created": 1797000000,
                "context_length": 32768,
                "pricing": {"prompt": "0.0000001", "completion": "0"},
            },
            {
                "id": "meta-llama/llama-guard-5",
                "created": 1797000000,
                "context_length": 128000,
                "pricing": {"prompt": "0.0000002", "completion": "0.0000002"},
            },
            {
                "id": "google/gemini-image-only",
                "created": 1797000000,
                "context_length": 128000,
                "architecture": {"output_modalities": ["image"]},
            },
            # Non-flagship prefix must be ignored
            {
                "id": "some-other-org/custom-model",
                "created": 1797000000,
                "context_length": 128000,
                "pricing": {"prompt": "0.000001", "completion": "0.000002"},
            },
            # Genuine new flagship models — should be discovered, newest first
            {
                "id": "x-ai/grok-5",
                "name": "xAI: Grok 5",
                "created": 1797000200,
                "context_length": 1000000,
                "top_provider": {"max_completion_tokens": 131072},
                "pricing": {
                    "prompt": "0.000003",
                    "completion": "0.000015",
                    "input_cache_read": "0.0000003",
                },
                "architecture": {"output_modalities": ["text"]},
            },
            {
                "id": "deepseek/deepseek-v5",
                "name": "DeepSeek: V5",
                "created": 1797000100,
                "context_length": 1048576,
                "pricing": {"prompt": "0.0000005", "completion": "0.000002"},
                "architecture": {"output_modalities": ["text"]},
            },
        ]

        found = discover_new_models(rows, live)
        self.assertEqual([m["id"] for m in found], ["x-ai/grok-5", "deepseek/deepseek-v5"])
        self.assertEqual(found[0]["context_length"], 1000000)
        self.assertEqual(found[0]["input_per_million"], 3.0)
        self.assertEqual(found[0]["output_per_million"], 15.0)
        self.assertEqual(found[0]["cached_input_per_million"], 0.3)

        # Recency filter works
        recent = discover_new_models(rows, live, since_epoch=1797000150)
        self.assertEqual([m["id"] for m in recent], ["x-ai/grok-5"])

        # Markdown formatting includes model IDs and prices
        md = format_discovery_markdown(found)
        self.assertIn("`x-ai/grok-5`", md)
        self.assertIn("$3.0000", md)
        self.assertIn("1,000,000", md)
        self.assertIn("No newly released flagship models", format_discovery_markdown([]))


if __name__ == "__main__":
    unittest.main()
