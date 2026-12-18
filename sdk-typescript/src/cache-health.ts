/**
 * Prompt-cache health extraction, thrash warnings, and deterministic tool-schema
 * canonicalization for the TokenTrimmer TypeScript SDK.
 *
 * This module has **zero third-party runtime dependencies**, so it can be
 * imported from `@tokentrimmer/client` or directly from
 * `@tokentrimmer/client/cache-health` without pulling in the `openai` SDK.
 *
 * Header contract (crates/core/src/routes/chat.rs):
 * - `x-tokentrimmer-provider-cache-read-tokens`
 * - `x-tokentrimmer-provider-cache-write-tokens`
 * - `x-tokentrimmer-provider-cache-status` (`hit` | `hit-and-write` | `write` | `thrash`)
 * - `x-tokentrimmer-provider-cache-saved-usd`
 *
 * Streaming SSE `tokentrimmer.usage` contract (crates/core/src/routes/sse.rs):
 * - `provider_cache_read_tokens`
 * - `provider_cache_write_tokens`
 * - `provider_cache_status`
 * - `provider_cache_saved_usd`
 *
 * @module
 */

/** Provider prompt-cache outcome classified by TokenTrimmer Gateway. */
export type ProviderCacheStatus = 'hit' | 'hit-and-write' | 'write' | 'thrash';

/** Structured provider prompt-cache health view extracted from headers or a stream. */
export interface ProviderCacheHealth {
  readTokens: number | null;
  writeTokens: number | null;
  status: ProviderCacheStatus | null;
  savedUsd: number | null;
  /** `read / (read + write)` in `[0, 1]` when `read + write > 0`, else `null`. */
  hitRatio: number | null;
  /** `true` when `status === 'thrash'`. */
  isThrashing: boolean;
}

/** Actionable warning emitted when prompt-cache thrashing (or a large cold write) is detected. */
export interface CacheThrashWarning {
  status: ProviderCacheStatus;
  readTokens: number;
  writeTokens: number;
  hitRatio: number | null;
  message: string;
  remediation: string;
}

/** Options controlling {@link warnOnCacheThrash}. */
export interface WarnOnCacheThrashOptions {
  /** Custom warning handler. Default: `(w) => console.warn(w.message)`. */
  onWarning?: (warning: CacheThrashWarning) => void;
  /** Optional label included in the warning message (e.g. route, feature, or model). */
  context?: string;
  /** Also warn on cold cache writes (`status === 'write'`). Default: `false`. */
  warnOnColdWrite?: boolean;
  /** Minimum `writeTokens` threshold when `warnOnColdWrite` is enabled. Default: `4096`. */
  minWriteTokens?: number;
}

const VALID_PROVIDER_CACHE_STATUSES = new Set<string>(['hit', 'hit-and-write', 'write', 'thrash']);

const HEADER_CACHE_READ_TOKENS = 'x-tokentrimmer-provider-cache-read-tokens';
const HEADER_CACHE_WRITE_TOKENS = 'x-tokentrimmer-provider-cache-write-tokens';
const HEADER_CACHE_STATUS = 'x-tokentrimmer-provider-cache-status';
const HEADER_CACHE_SAVED_USD = 'x-tokentrimmer-provider-cache-saved-usd';

const DEFAULT_MIN_WRITE_TOKENS = 4096;

const DEFAULT_REMEDIATION =
  'Stabilize the prompt prefix: canonicalize tool schemas with canonicalizeTools(), ' +
  'remove volatile values (timestamps, UUIDs, request IDs) from system prompts, ' +
  'or run `tt-inspect --fix` to detect and fix cache-busting patterns.';

/**
 * Deterministic prompt-cache status classification matching Gateway semantics
 * (`crates/core/src/routes/chat.rs::classify_provider_cache_status`).
 *
 * - `(0, 0) => null`
 * - `(r > 0, 0) => 'hit'`
 * - `(0, w > 0) => 'write'`
 * - `(r >= w) => 'hit-and-write'`
 * - `(r < w) => 'thrash'`
 *
 * Safely returns `null` for negative or non-finite inputs.
 */
export function classifyProviderCacheStatus(
  readTokens: number,
  writeTokens: number,
): ProviderCacheStatus | null {
  if (
    typeof readTokens !== 'number' ||
    typeof writeTokens !== 'number' ||
    !Number.isFinite(readTokens) ||
    !Number.isFinite(writeTokens) ||
    readTokens < 0 ||
    writeTokens < 0
  ) {
    return null;
  }
  if (readTokens === 0 && writeTokens === 0) return null;
  if (readTokens > 0 && writeTokens === 0) return 'hit';
  if (readTokens === 0 && writeTokens > 0) return 'write';
  if (readTokens >= writeTokens) return 'hit-and-write';
  return 'thrash';
}

function parseNonNegSafeInt(value: unknown): number | null {
  if (typeof value === 'number') {
    return Number.isSafeInteger(value) && value >= 0 ? value : null;
  }
  if (typeof value === 'string') {
    const trimmed = value.trim();
    if (trimmed === '' || !/^\d+$/.test(trimmed)) return null;
    const n = Number(trimmed);
    return Number.isSafeInteger(n) && n >= 0 ? n : null;
  }
  return null;
}

function parseNonNegFiniteFloat(value: unknown): number | null {
  if (typeof value === 'number') {
    return Number.isFinite(value) && value >= 0 ? value : null;
  }
  if (typeof value === 'string') {
    const trimmed = value.trim();
    if (trimmed === '') return null;
    const n = Number(trimmed);
    return Number.isFinite(n) && n >= 0 ? n : null;
  }
  return null;
}

function parseProviderCacheStatus(value: unknown): ProviderCacheStatus | null {
  if (typeof value !== 'string') return null;
  const normalized = value.trim().toLowerCase();
  if (!VALID_PROVIDER_CACHE_STATUSES.has(normalized)) return null;
  return normalized as ProviderCacheStatus;
}

function buildProviderCacheHealth(
  readTokens: number | null,
  writeTokens: number | null,
  rawStatus: unknown,
  savedUsd: number | null,
): ProviderCacheHealth {
  const parsedStatus = parseProviderCacheStatus(rawStatus);
  const hasTokenCounts = readTokens !== null || writeTokens !== null;
  const status =
    parsedStatus ??
    (hasTokenCounts ? classifyProviderCacheStatus(readTokens ?? 0, writeTokens ?? 0) : null);

  const effectiveRead = readTokens ?? 0;
  const effectiveWrite = writeTokens ?? 0;
  const total = effectiveRead + effectiveWrite;
  const hitRatio = hasTokenCounts && total > 0 ? effectiveRead / total : null;

  return {
    readTokens,
    writeTokens,
    status,
    savedUsd,
    hitRatio,
    isThrashing: status === 'thrash',
  };
}

function readHeader(headers: unknown, targetLower: string): unknown {
  if (headers == null) return undefined;
  if (headers instanceof Headers) {
    return headers.get(targetLower);
  }
  if (Array.isArray(headers)) {
    let found: unknown = undefined;
    for (const entry of headers) {
      if (
        Array.isArray(entry) &&
        typeof entry[0] === 'string' &&
        entry[0].toLowerCase() === targetLower
      ) {
        found = entry[1];
      }
    }
    return found;
  }
  if (typeof headers === 'object') {
    const maybeGet = (headers as { get?: unknown }).get;
    if (typeof maybeGet === 'function') {
      try {
        const val = (maybeGet as (name: string) => unknown).call(headers, targetLower);
        if (val !== undefined && val !== null) return val;
      } catch {
        // Fall through to plain object entry lookup if `get` is unrelated.
      }
    }
    for (const [key, value] of Object.entries(headers as Record<string, unknown>)) {
      if (key.toLowerCase() === targetLower) {
        return Array.isArray(value) ? value[0] : value;
      }
    }
  }
  return undefined;
}

/**
 * Extract {@link ProviderCacheHealth} from response headers.
 *
 * Accepts a `Headers` instance, a plain `Record<string, unknown>` (case-insensitive),
 * or `[string, unknown][]` header pairs. Falls back to
 * {@link classifyProviderCacheStatus} when read/write token headers are present
 * and the status header is absent or unrecognized.
 */
export function extractProviderCacheHealth(headers: unknown): ProviderCacheHealth {
  const readTokens = parseNonNegSafeInt(readHeader(headers, HEADER_CACHE_READ_TOKENS));
  const writeTokens = parseNonNegSafeInt(readHeader(headers, HEADER_CACHE_WRITE_TOKENS));
  const rawStatus = readHeader(headers, HEADER_CACHE_STATUS);
  const savedUsd = parseNonNegFiniteFloat(readHeader(headers, HEADER_CACHE_SAVED_USD));

  return buildProviderCacheHealth(readTokens, writeTokens, rawStatus, savedUsd);
}

/**
 * Extract {@link ProviderCacheHealth} from a streaming `StreamCost` (or any
 * object carrying camelCase `providerCache*` fields, including `TokenTrimmerMeta`).
 */
export function providerCacheHealthFromStream(
  cost:
    | {
        providerCacheReadTokens?: number | null;
        providerCacheWriteTokens?: number | null;
        providerCacheStatus?: ProviderCacheStatus | null;
        providerCacheSavedUsd?: number | null;
      }
    | null
    | undefined,
): ProviderCacheHealth {
  if (cost == null) {
    return {
      readTokens: null,
      writeTokens: null,
      status: null,
      savedUsd: null,
      hitRatio: null,
      isThrashing: false,
    };
  }

  const readTokens = parseNonNegSafeInt(cost.providerCacheReadTokens);
  const writeTokens = parseNonNegSafeInt(cost.providerCacheWriteTokens);
  const savedUsd = parseNonNegFiniteFloat(cost.providerCacheSavedUsd);

  return buildProviderCacheHealth(readTokens, writeTokens, cost.providerCacheStatus, savedUsd);
}

/**
 * Emit an actionable warning when prompt-cache thrashing is detected (or when
 * `warnOnColdWrite` is enabled and a cold write meets `minWriteTokens`).
 *
 * Returns `null` without invoking `onWarning` / `console.warn` when cache
 * health is healthy (`hit`, `hit-and-write`, below-threshold `write`) or
 * unmeasured (`status === null`).
 */
export function warnOnCacheThrash(
  health: ProviderCacheHealth,
  options: WarnOnCacheThrashOptions = {},
): CacheThrashWarning | null {
  const warnOnColdWrite = options.warnOnColdWrite ?? false;
  const minWriteTokens =
    options.minWriteTokens !== undefined &&
    Number.isFinite(options.minWriteTokens) &&
    options.minWriteTokens >= 0
      ? options.minWriteTokens
      : DEFAULT_MIN_WRITE_TOKENS;

  const isColdWrite =
    warnOnColdWrite &&
    health.status === 'write' &&
    (health.writeTokens ?? 0) >= minWriteTokens;

  if (!health.isThrashing && !isColdWrite) {
    return null;
  }

  const status: ProviderCacheStatus = health.status ?? 'thrash';
  const readTokens = health.readTokens ?? 0;
  const writeTokens = health.writeTokens ?? 0;
  const hitRatio = health.hitRatio;

  const prefix =
    options.context && options.context.length > 0
      ? `[TokenTrimmer:${options.context}]`
      : '[TokenTrimmer]';
  const ratioText = hitRatio !== null ? ` (hit ratio ${(hitRatio * 100).toFixed(1)}%)` : '';
  const headline =
    status === 'thrash'
      ? `Prompt cache thrashing detected: wrote ${writeTokens} tokens vs read ${readTokens} tokens${ratioText}.`
      : `Large cold prompt cache write detected: wrote ${writeTokens} tokens (read ${readTokens} tokens)${ratioText}.`;

  const remediation = DEFAULT_REMEDIATION;
  const message = `${prefix} ${headline} ${remediation}`;

  const warning: CacheThrashWarning = {
    status,
    readTokens,
    writeTokens,
    hitRatio,
    message,
    remediation,
  };

  const handler = options.onWarning ?? ((w: CacheThrashWarning) => console.warn(w.message));
  handler(warning);
  return warning;
}

function compareCodePoint(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

function canonicalizeValue(value: unknown): unknown {
  if (value === null || typeof value !== 'object') {
    return value;
  }
  if (Array.isArray(value)) {
    return value.map(canonicalizeValue);
  }
  const rec = value as Record<string, unknown>;
  const keys = Object.keys(rec).sort(compareCodePoint);
  const out: Record<string, unknown> = {};
  for (const key of keys) {
    const v = rec[key];
    if (v === undefined) continue;
    out[key] = canonicalizeValue(v);
  }
  return out;
}

function extractToolName(tool: unknown): string | null {
  if (tool === null || typeof tool !== 'object' || Array.isArray(tool)) {
    return null;
  }
  const rec = tool as Record<string, unknown>;
  if (typeof rec.name === 'string' && rec.name.length > 0) {
    return rec.name;
  }
  const fn = rec.function;
  if (fn !== null && typeof fn === 'object' && !Array.isArray(fn)) {
    const fnName = (fn as Record<string, unknown>).name;
    if (typeof fnName === 'string' && fnName.length > 0) {
      return fnName;
    }
  }
  if (typeof rec.name === 'string') {
    return rec.name;
  }
  return null;
}

/**
 * Pure, lossless, non-mutating deterministic canonicalizer for OpenAI
 * (`{ type: 'function', function: { name, ... } }`) and Anthropic
 * (`{ name, input_schema, ... }`) tool definitions.
 *
 * - Recursively deep-clones objects with keys sorted lexicographically by
 *   Unicode code point (`a < b ? -1 : a > b ? 1 : 0`), omitting `undefined`
 *   keys while preserving `null`, nested arrays in their original order, and
 *   primitives.
 * - Stably sorts the top-level tool array by extracted tool name
 *   (`tool.name` or `tool.function.name`), breaking ties deterministically by
 *   `JSON.stringify(canonicalTool)`.
 * - Never mutates the caller's array or nested objects.
 */
export function canonicalizeTools<T extends readonly unknown[]>(tools: T): T {
  const decorated = tools.map((tool, index) => {
    const canonical = canonicalizeValue(tool);
    const name = extractToolName(canonical);
    const serialized = JSON.stringify(canonical) ?? '';
    return { canonical, name, serialized, index };
  });

  decorated.sort((a, b) => {
    const aHasName = a.name !== null ? 0 : 1;
    const bHasName = b.name !== null ? 0 : 1;
    if (aHasName !== bHasName) return aHasName - bHasName;
    if (a.name !== null && b.name !== null) {
      const nameCmp = compareCodePoint(a.name, b.name);
      if (nameCmp !== 0) return nameCmp;
    }
    const jsonCmp = compareCodePoint(a.serialized, b.serialized);
    if (jsonCmp !== 0) return jsonCmp;
    return a.index - b.index;
  });

  return decorated.map((item) => item.canonical) as unknown as T;
}
