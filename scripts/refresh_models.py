#!/usr/bin/env python3
"""Model-catalog (context-window) drift detector, writer, and new-model discoverer.

Reconciles `crates/shared/data/models.toml` context windows against OpenRouter's
live models API, mirroring `refresh-pricing.py`. Detects drift (report, exit 1),
rewrites drifted `max_input_tokens` lines in place with `--write` so the
model-catalog-refresh workflow can open a REVIEWED PR, or discovers newly
released flagship chat models missing from `models.toml` via `--discover-new`.

Usage:
  python3 scripts/refresh_models.py                        # report; exit 1 if drift
  python3 scripts/refresh_models.py --json                 # machine-readable drift report
  python3 scripts/refresh_models.py --write                # rewrite models.toml in place
  python3 scripts/refresh_models.py --discover-new         # Markdown report of new flagship models
  python3 scripts/refresh_models.py --discover-new --json  # JSON array of new flagship models
  python3 scripts/refresh_models.py --discover-new --since-days 30 --json

Exit codes: 0 = no drift (or --write / --discover-new succeeded); 1 = drift found
(report mode); 2 = could not fetch/read the source. Stdlib only (Python 3.11+).
"""
from __future__ import annotations

import json
import re
import sys
import time
import tomllib
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

OPENROUTER_URL = "https://openrouter.ai/api/v1/models"
CATALOG = Path(__file__).resolve().parent.parent / "crates/shared/data/models.toml"

# (catalog provider, model) -> OpenRouter slug for rows OpenRouter authoritatively
# reports a context window for (native first-party flagships; same slug forms as
# refresh-pricing.py). The `openrouter` provider's rows map to themselves (their
# model id IS the slug). Rows absent here are reported "manual" (never drift).
SLUG = {
    ("openai", "gpt-6.3-astra"): "openai/gpt-6.3-astra",
    ("openai", "gpt-6.2-astra"): "openai/gpt-6.2-astra",
    ("openai", "gpt-6.2-sol"): "openai/gpt-6.2-sol",
    ("openai", "gpt-6.1-terra"): "openai/gpt-6.1-terra",
    ("openai", "gpt-6-luna"): "openai/gpt-6-luna",
    ("openai", "gpt-5.6-sol"): "openai/gpt-5.6-sol",
    ("openai", "gpt-5.6-terra"): "openai/gpt-5.6-terra",
    ("openai", "gpt-5.6-luna"): "openai/gpt-5.6-luna",
    ("openai", "gpt-5.5"): "openai/gpt-5.5",
    ("openai", "gpt-5.4"): "openai/gpt-5.4",
    ("openai", "gpt-4.1"): "openai/gpt-4.1",
    ("openai", "gpt-4.1-mini"): "openai/gpt-4.1-mini",
    ("openai", "gpt-4o"): "openai/gpt-4o",
    ("openai", "gpt-4o-mini"): "openai/gpt-4o-mini",
    ("openai", "o3"): "openai/o3",
    ("openai", "o4-mini"): "openai/o4-mini",
    ("anthropic", "claude-fable-5-2"): "anthropic/claude-fable-5.2",
    ("anthropic", "claude-mythos-5-2"): "anthropic/claude-mythos-5.2",
    ("anthropic", "claude-opus-5-5"): "anthropic/claude-opus-5.5",
    ("anthropic", "claude-sonnet-5-5"): "anthropic/claude-sonnet-5.5",
    ("anthropic", "claude-haiku-5-5"): "anthropic/claude-haiku-5.5",
    ("anthropic", "claude-sonnet-5"): "anthropic/claude-sonnet-5",
    ("anthropic", "claude-opus-5"): "anthropic/claude-opus-5",
    ("anthropic", "claude-haiku-4-5"): "anthropic/claude-haiku-4.5",
    ("anthropic", "claude-sonnet-4-6"): "anthropic/claude-sonnet-4.6",
    ("anthropic", "claude-opus-4-7"): "anthropic/claude-opus-4.7",
    ("anthropic", "claude-opus-4-8"): "anthropic/claude-opus-4.8",
    ("gemini", "gemini-4-carbon"): "google/gemini-4-carbon",
    ("gemini", "gemini-4-neon"): "google/gemini-4-neon",
    ("gemini", "gemini-4-hydrogen"): "google/gemini-4-hydrogen",
    ("gemini", "gemini-3.8-flash"): "google/gemini-3.8-flash",
    ("gemini", "gemini-3.7-flash"): "google/gemini-3.7-flash",
    ("gemini", "gemini-3.6-flash"): "google/gemini-3.6-flash",
    ("gemini", "gemini-3.5-flash-lite"): "google/gemini-3.5-flash-lite",
    ("gemini", "gemini-3.5-flash"): "google/gemini-3.5-flash",
    ("gemini", "gemini-3.1-pro"): "google/gemini-3.1-pro-preview",
    ("gemini", "gemini-3.1-flash-lite"): "google/gemini-3.1-flash-lite",
    ("mistral", "mistral-large-4-0"): "mistralai/mistral-large-4-0",
    ("mistral", "mistral-5-flash"): "mistralai/mistral-5-flash",
    ("mistral", "mistral-5-nano"): "mistralai/mistral-5-nano",
}

DISCOVER_PREFIXES = (
    "openai/",
    "anthropic/",
    "google/",
    "deepseek/",
    "x-ai/",
    "qwen/",
    "moonshotai/",
    "z-ai/",
    "mistralai/",
    "meta-llama/",
)

IGNORED_VARIANT_SUFFIXES = (
    ":free",
    ":batch",
    ":tee",
    ":extended",
    ":thinking",
    ":nitro",
    ":exacto",
)

IGNORED_NON_CHAT_KEYWORDS = (
    "audio",
    "image",
    "embed",
    "guard",
    "tts",
    "whisper",
    "realtime",
    "moderation",
    "safeguard",
    "transcribe",
    "dall-e",
    "sora",
    "veo",
    "imagen",
    "lyria",
    "voxtral",
)


class Drift:
    """A single context-window discrepancy."""

    def __init__(self, provider: str, model: str, current: int, proposed: int):
        self.provider = provider
        self.model = model
        self.current = current
        self.proposed = proposed

    def __eq__(self, other: object) -> bool:
        return isinstance(other, Drift) and (
            self.provider,
            self.model,
            self.current,
            self.proposed,
        ) == (other.provider, other.model, other.current, other.proposed)

    def __repr__(self) -> str:
        return f"Drift({self.provider}/{self.model}: {self.current} -> {self.proposed})"


def slug_for(provider: str, model: str) -> str | None:
    """OpenRouter slug for a catalog row, or None if not auto-checkable."""
    if provider == "openrouter":
        return model  # the id is already an OpenRouter slug
    return SLUG.get((provider, model))


def models_rows(path: Path) -> list[dict]:
    return tomllib.loads(path.read_text()).get("model", [])


def fetch_openrouter_models(source_file: Path | None = None) -> list[dict]:
    """Raw list of model objects from OpenRouter's models API (or local JSON)."""
    if source_file is not None:
        payload = json.loads(source_file.read_text(encoding="utf-8"))
    else:
        req = urllib.request.Request(OPENROUTER_URL, headers={"User-Agent": "tt-model-refresh"})
        with urllib.request.urlopen(req, timeout=30) as resp:
            payload = json.load(resp)
    return list(payload.get("data", []))


def fetch_openrouter(source_file: Path | None = None) -> dict[str, int]:
    """`id -> context_length` from OpenRouter's models API."""
    out: dict[str, int] = {}
    for m in fetch_openrouter_models(source_file=source_file):
        cl = m.get("context_length")
        if isinstance(cl, int) and cl > 0:
            out[m["id"]] = cl
    return out


def _per_m(token_price: str | float | None) -> float | None:
    if token_price in (None, ""):
        return None
    try:
        return round(float(token_price) * 1_000_000, 6)
    except (TypeError, ValueError):
        return None


def _normalize_id(model_id: str) -> str:
    return model_id.strip().lower().replace(".", "-")


def _known_catalog_identifiers(rows: list[dict]) -> set[str]:
    """Collect full slugs, mapped SLUG values, and normalized short model ids."""
    known: set[str] = set()
    for r in rows:
        provider = str(r.get("provider", "")).lower()
        model = str(r.get("model", "")).lower()
        known.add(model)
        known.add(_normalize_id(model))
        if "/" in model:
            short = model.split("/", 1)[1]
            known.add(short)
            known.add(_normalize_id(short))
        mapped = slug_for(provider, str(r.get("model", "")))
        if mapped:
            m_low = mapped.lower()
            known.add(m_low)
            known.add(_normalize_id(m_low))
            if "/" in m_low:
                short = m_low.split("/", 1)[1]
                known.add(short)
                known.add(_normalize_id(short))
    return known


def discover_new_models(
    rows: list[dict],
    openrouter_models: list[dict],
    *,
    since_epoch: int | None = None,
) -> list[dict]:
    """Find newly released flagship non-variant chat models missing from `rows`."""
    known = _known_catalog_identifiers(rows)
    discovered: list[dict] = []

    for m in openrouter_models:
        mid = str(m.get("id", "")).strip()
        if not mid:
            continue
        low = mid.lower()

        if not low.startswith(DISCOVER_PREFIXES):
            continue
        if any(low.endswith(suffix) for suffix in IGNORED_VARIANT_SUFFIXES) or ":" in low:
            continue
        if any(keyword in low for keyword in IGNORED_NON_CHAT_KEYWORDS):
            continue

        arch = m.get("architecture") or {}
        out_modalities = arch.get("output_modalities")
        if isinstance(out_modalities, list) and "text" not in out_modalities:
            continue

        short = low.split("/", 1)[1]
        if (
            low in known
            or _normalize_id(low) in known
            or short in known
            or _normalize_id(short) in known
        ):
            continue

        raw_created = m.get("created")
        created = int(raw_created) if isinstance(raw_created, (int, float)) else 0
        if since_epoch is not None and created < since_epoch:
            continue

        pricing = m.get("pricing") or {}
        top_provider = m.get("top_provider") or {}
        ctx = m.get("context_length")
        max_out = top_provider.get("max_completion_tokens")

        discovered.append(
            {
                "id": mid,
                "name": str(m.get("name") or mid),
                "created": created,
                "created_date": (
                    datetime.fromtimestamp(created, tz=timezone.utc).strftime("%Y-%m-%d")
                    if created > 0
                    else None
                ),
                "context_length": int(ctx) if isinstance(ctx, int) and ctx > 0 else None,
                "max_completion_tokens": (
                    int(max_out) if isinstance(max_out, int) and max_out > 0 else None
                ),
                "input_per_million": _per_m(pricing.get("prompt")),
                "output_per_million": _per_m(pricing.get("completion")),
                "cached_input_per_million": _per_m(pricing.get("input_cache_read")),
                "cache_write_per_million": _per_m(pricing.get("input_cache_write")),
            }
        )

    discovered.sort(key=lambda item: (-item["created"], item["id"]))
    return discovered


def format_discovery_markdown(discovered: list[dict], *, limit: int = 50) -> str:
    """Format discovered flagship models as a Markdown report table."""
    if not discovered:
        return "No newly released flagship models missing from `models.toml`."

    def fmt_usd(val: float | None) -> str:
        return "—" if val is None else f"${val:.4f}"

    def fmt_int(val: int | None) -> str:
        return "—" if val is None else f"{val:,}"

    lines = [
        f"## Newly released flagship models not yet in `models.toml` ({len(discovered)} found)",
        "",
        "| Model ID | Released | Context | Input $/1M | Output $/1M | Cache Read $/1M |",
        "|---|---|--:|--:|--:|--:|",
    ]
    for item in discovered[:limit]:
        lines.append(
            f"| `{item['id']}` | {item.get('created_date') or '—'} | "
            f"{fmt_int(item.get('context_length'))} | "
            f"{fmt_usd(item.get('input_per_million'))} | "
            f"{fmt_usd(item.get('output_per_million'))} | "
            f"{fmt_usd(item.get('cached_input_per_million'))} |"
        )
    if len(discovered) > limit:
        lines.append("")
        lines.append(f"_Showing the {limit} most recent of {len(discovered)} candidates._")
    return "\n".join(lines)


def detect_window_drift(rows: list[dict], ctx_by_slug: dict[str, int]) -> list[Drift]:
    """Rows whose `max_input_tokens` differs from OpenRouter's `context_length`."""
    out: list[Drift] = []
    for r in rows:
        slug = slug_for(r["provider"], r["model"])
        if slug is None:
            continue
        ctx = ctx_by_slug.get(slug)
        if ctx is None:
            continue
        if int(r["max_input_tokens"]) != int(ctx):
            out.append(Drift(r["provider"], r["model"], int(r["max_input_tokens"]), int(ctx)))
    return out


def apply_window_fixes(toml_text: str, fixes: list[Drift]) -> str:
    """Rewrite each drifted model's `max_input_tokens` line in place (matched by
    provider+model within its `[[model]]` block); comment/format-preserving."""
    text = toml_text
    for fx in fixes:
        text = _replace_window(text, fx.provider, fx.model, fx.proposed)
    return text


def _replace_window(text: str, provider: str, model: str, new_val: int) -> str:
    # Split into parts that each START with a [[model]] header (lookahead keeps
    # the delimiter), so "".join(parts) reconstructs the file byte-for-byte.
    parts = re.split(r"(?m)(?=^\[\[model\]\]\s*$)", text)
    pat_p = re.compile(rf'(?m)^provider = "{re.escape(provider)}"\s*$')
    pat_m = re.compile(rf'(?m)^model = "{re.escape(model)}"\s*$')
    for i, part in enumerate(parts):
        if pat_p.search(part) and pat_m.search(part):
            new_part, n = re.subn(
                r"(?m)^(max_input_tokens = )\d+", rf"\g<1>{new_val}", part, count=1
            )
            if n == 0:
                raise ValueError(
                    f"[[model]] block for {provider}/{model} has no max_input_tokens line"
                )
            parts[i] = new_part
            return "".join(parts)
    # detect_window_drift parsed this row from the same file, so a miss here means
    # the format changed — fail loud rather than silently write nothing.
    raise ValueError(
        f"no [[model]] block found for {provider}/{model} — models.toml format may have changed"
    )


def _arg_value(argv: list[str], flag: str) -> str | None:
    for i, tok in enumerate(argv):
        if tok == flag and i + 1 < len(argv):
            return argv[i + 1]
        if tok.startswith(flag + "="):
            return tok.split("=", 1)[1]
    return None


def main(argv: list[str]) -> int:
    write = "--write" in argv
    as_json = "--json" in argv
    discover = "--discover-new" in argv
    source_raw = _arg_value(argv, "--source-file")
    source_file = Path(source_raw) if source_raw else None
    since_days_raw = _arg_value(argv, "--since-days")
    since_epoch: int | None = None
    if since_days_raw is not None:
        try:
            days = int(since_days_raw)
        except ValueError:
            print(f"invalid --since-days value: {since_days_raw}", file=sys.stderr)
            return 2
        since_epoch = int(time.time()) - days * 86400

    rows = models_rows(CATALOG)
    try:
        raw_models = fetch_openrouter_models(source_file=source_file)
    except Exception as e:  # noqa: BLE001
        print(f"could not fetch OpenRouter models: {e}", file=sys.stderr)
        return 2

    if discover:
        found = discover_new_models(rows, raw_models, since_epoch=since_epoch)
        if as_json:
            print(json.dumps(found, indent=2))
        else:
            print(format_discovery_markdown(found))
        return 0

    ctx = {
        m["id"]: int(m["context_length"])
        for m in raw_models
        if isinstance(m.get("context_length"), int) and m["context_length"] > 0
    }
    drift = detect_window_drift(rows, ctx)

    if as_json:
        print(json.dumps([d.__dict__ for d in drift], indent=2))
    elif not drift:
        print("model catalog context windows: no drift vs OpenRouter")
    else:
        print(f"context-window drift ({len(drift)} model(s)):")
        for d in drift:
            print(f"  {d.provider}/{d.model}: {d.current} -> {d.proposed}")

    if write:
        if drift:
            CATALOG.write_text(apply_window_fixes(CATALOG.read_text(), drift))
            print(f"wrote {len(drift)} window fix(es) to {CATALOG}")
        return 0
    return 1 if drift else 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
