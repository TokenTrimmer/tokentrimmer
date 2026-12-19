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
    let canonical = canonicalizeValue(tool);
    if (isPlainRecord(canonical)) {
      let rec: Record<string, unknown> = canonical;
      if (Array.isArray(rec.functionDeclarations)) {
        rec = {
          ...rec,
          functionDeclarations: canonicalizeTools(rec.functionDeclarations),
        };
      }
      if (Array.isArray(rec.function_declarations)) {
        rec = {
          ...rec,
          function_declarations: canonicalizeTools(rec.function_declarations),
        };
      }
      canonical = rec;
    }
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

// --- Standalone zero-lock-in cache-hygiene wrappers -------------------------

/** Anthropic prompt-cache breakpoint TTL. */
export type AnthropicCacheTtl = '5m' | '1h';

/** Options controlling {@link prepareAnthropicCache}. */
export interface PrepareAnthropicCacheOptions {
  /** Cache TTL for newly placed breakpoints (`'5m'` omits `ttl`; `'1h'` sets `ttl: '1h'`). Default: `'5m'`. */
  ttl?: AnthropicCacheTtl;
  /** Whether to deterministically canonicalize `params.tools`. Default: `true`. */
  canonicalizeTools?: boolean;
  /** Whether to place `cache_control` on `tools[last]` when `tools` is non-empty and lacks `cache_control`. Default: `true`. */
  cacheTools?: boolean;
  /** Whether to place `cache_control` on `system[last]` when `system` is non-empty and lacks `cache_control`. Default: `true`. */
  cacheSystem?: boolean;
  /**
   * Optional callback invoked when volatile markers (ISO dates, UUIDs,
   * `current_time`, `request_id`, `session_id`) are detected in leading static
   * `system` text.
   */
  onVolatileWarning?: (markers: string[]) => void;
}

/** OpenAI prompt-cache retention policy. */
export type OpenAIPromptCacheRetention = 'in_memory' | '24h';

/** Options controlling {@link prepareOpenAICache}. */
export interface PrepareOpenAICacheOptions {
  /**
   * Optional stable namespace/prefix segment for derived `prompt_cache_key`
   * values (`tt-cache-<prefix>-<sha256_12>`). Defaults to sanitized `params.model`
   * or `'default'`.
   */
  namespace?: string;
  /** Optional `prompt_cache_retention` (`'in_memory'` | `'24h'`), applied only when not already set. */
  retention?: OpenAIPromptCacheRetention;
  /** Whether to deterministically canonicalize `params.tools`. Default: `true`. */
  canonicalizeTools?: boolean;
}

/** Options controlling {@link wrapAnthropic}. */
export interface WrapAnthropicOptions extends PrepareAnthropicCacheOptions {
  /**
   * Emit warnings when provider cache thrashing is detected on responses or
   * streams. Pass `true` (default) for default `console.warn` warnings,
   * `false` to disable, or a {@link WarnOnCacheThrashOptions} object.
   */
  warnOnCacheThrash?: boolean | WarnOnCacheThrashOptions;
  /** Optional callback invoked with extracted {@link ProviderCacheHealth} on responses or streams carrying `.usage`. */
  onCacheHealth?: (health: ProviderCacheHealth) => void;
}

/** Options controlling {@link wrapOpenAI}. */
export interface WrapOpenAIOptions extends PrepareOpenAICacheOptions {
  /**
   * Emit warnings when provider cache thrashing is detected on responses or
   * streams. Pass `true` (default) for default `console.warn` warnings,
   * `false` to disable, or a {@link WarnOnCacheThrashOptions} object.
   */
  warnOnCacheThrash?: boolean | WarnOnCacheThrashOptions;
  /** Optional callback invoked with extracted {@link ProviderCacheHealth} on responses or streams carrying `.usage`. */
  onCacheHealth?: (health: ProviderCacheHealth) => void;
}

/** Structured warning code emitted by {@link prepareGeminiCache}. */
export type GeminiCacheWarningCode =
  | 'volatile_system_instruction'
  | 'ttl_defaulted'
  | 'ttl_clamped_max_24h'
  | 'ttl_invalid_defaulted';

/** Structured warning emitted by {@link prepareGeminiCache}. */
export interface GeminiCacheWarning {
  code: GeminiCacheWarningCode;
  message: string;
  /** Detected volatile marker ids when `code === 'volatile_system_instruction'`. */
  markers?: string[];
  /** Original caller-supplied TTL before defaulting/clamping, when applicable. */
  originalTtl?: string | number;
  /** Applied safe TTL string (e.g. `'3600s'` or `'86400s'`), when applicable. */
  appliedTtl?: string;
}

/** Options controlling {@link prepareGeminiCache}. */
export interface PrepareGeminiCacheOptions {
  /** Whether to deterministically canonicalize `tools` and `functionDeclarations` / `function_declarations`. Default: `true`. */
  canonicalizeTools?: boolean;
  /**
   * Optional callback invoked when volatile markers (ISO dates/timestamps, UUIDs,
   * `current_time`, `request_id`, `session_id`) are detected in `systemInstruction`
   * or `system_instruction`.
   */
  onVolatileWarning?: (markers: string[]) => void;
  /**
   * When `true`, builds a safe Gemini `CachedContent` creation payload in
   * `cachedContent` with default `ttl: '3600s'` (clamped to `<= '86400s'`).
   * Automatically enabled if `ttl` or `displayName` is specified unless explicitly set to `false`.
   */
  buildCachedContent?: boolean;
  /**
   * Explicit TTL for `CachedContent` creation (e.g. `'3600s'`, `'2h'`, or
   * numeric seconds `3600`). Defaults to `'3600s'`; clamped to max `'86400s'` (24h).
   */
  ttl?: string | number;
  /** Optional `displayName` attached to the built `CachedContent` payload. */
  displayName?: string;
  /** Optional `model` override for the built `CachedContent` payload. */
  model?: string;
}

/** Structured result returned by {@link prepareGeminiCache}. */
export interface PreparedGeminiCache<T extends object = Record<string, unknown>> {
  /** Non-mutated copy of `payload` with deterministically canonicalized tools. */
  payload: T;
  /** Structured warnings detected during preparation. */
  warnings: GeminiCacheWarning[];
  /** Detected volatile marker ids inside `systemInstruction` / `system_instruction`. */
  volatileMarkers: string[];
  /** Safe Gemini `CachedContent` creation payload when requested, else `null`. */
  cachedContent: Record<string, unknown> | null;
}

/** Options controlling {@link wrapGemini}. */
export interface WrapGeminiOptions {
  /** Whether to deterministically canonicalize outbound `tools` / `functionDeclarations`. Default: `true`. */
  canonicalizeTools?: boolean;
  /**
   * Optional callback invoked when volatile markers (ISO dates/timestamps, UUIDs,
   * `current_time`, `request_id`, `session_id`) are detected in `systemInstruction`
   * or `system_instruction`.
   */
  onVolatileWarning?: (markers: string[]) => void;
  /**
   * Emit warnings when provider cache thrashing is detected on responses or
   * streams. Pass `true` (default) for default `console.warn` warnings,
   * `false` to disable, or a {@link WarnOnCacheThrashOptions} object.
   */
  warnOnCacheThrash?: boolean | WarnOnCacheThrashOptions;
  /** Optional callback invoked with extracted {@link ProviderCacheHealth} on responses or streams carrying `usageMetadata`. */
  onCacheHealth?: (health: ProviderCacheHealth) => void;
}

const MAX_ANTHROPIC_CACHE_BREAKPOINTS = 4;

const VOLATILE_PATTERNS: ReadonlyArray<readonly [string, RegExp]> = [
  ['iso_date', /(?:^|\D)20\d{2}-(?:0[1-9]|1[0-2])-(?:0[1-9]|[12]\d|3[01])(?:\D|$)/],
  ['uuid', /\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/i],
  ['current_time', /\bcurrent_time\b/i],
  ['request_id', /\brequest_id\b/i],
  ['session_id', /\bsession_id\b/i],
];

// FIPS 180-4 SHA-256 round constants — pure TypeScript, zero Node/third-party deps
// so `@tokentrimmer/client/cache-health` runs identically in Node, Edge, and browsers.
const SHA256_K = new Uint32Array([
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
]);

function rotr32(x: number, n: number): number {
  return (x >>> n) | (x << (32 - n));
}

function sha256Hex(input: string): string {
  const bytes = new TextEncoder().encode(input);
  const bitLen = bytes.length * 8;
  const paddedLen = Math.ceil((bytes.length + 9) / 64) * 64;
  const padded = new Uint8Array(paddedLen);
  padded.set(bytes);
  padded[bytes.length] = 0x80;
  const view = new DataView(padded.buffer);
  view.setUint32(paddedLen - 8, Math.floor(bitLen / 0x100000000), false);
  view.setUint32(paddedLen - 4, bitLen >>> 0, false);

  let h0 = 0x6a09e667;
  let h1 = 0xbb67ae85;
  let h2 = 0x3c6ef372;
  let h3 = 0xa54ff53a;
  let h4 = 0x510e527f;
  let h5 = 0x9b05688c;
  let h6 = 0x1f83d9ab;
  let h7 = 0x5be0cd19;

  const w = new Uint32Array(64);
  for (let offset = 0; offset < paddedLen; offset += 64) {
    for (let i = 0; i < 16; i++) {
      w[i] = view.getUint32(offset + i * 4, false);
    }
    for (let i = 16; i < 64; i++) {
      const w15 = w[i - 15]!;
      const w2 = w[i - 2]!;
      const s0 = rotr32(w15, 7) ^ rotr32(w15, 18) ^ (w15 >>> 3);
      const s1 = rotr32(w2, 17) ^ rotr32(w2, 19) ^ (w2 >>> 10);
      w[i] = (w[i - 16]! + s0 + w[i - 7]! + s1) >>> 0;
    }

    let a = h0;
    let b = h1;
    let c = h2;
    let d = h3;
    let e = h4;
    let f = h5;
    let g = h6;
    let h = h7;

    for (let i = 0; i < 64; i++) {
      const S1 = rotr32(e, 6) ^ rotr32(e, 11) ^ rotr32(e, 25);
      const ch = (e & f) ^ (~e & g);
      const temp1 = (h + S1 + ch + SHA256_K[i]! + w[i]!) >>> 0;
      const S0 = rotr32(a, 2) ^ rotr32(a, 13) ^ rotr32(a, 22);
      const maj = (a & b) ^ (a & c) ^ (b & c);
      const temp2 = (S0 + maj) >>> 0;

      h = g;
      g = f;
      f = e;
      e = (d + temp1) >>> 0;
      d = c;
      c = b;
      b = a;
      a = (temp1 + temp2) >>> 0;
    }

    h0 = (h0 + a) >>> 0;
    h1 = (h1 + b) >>> 0;
    h2 = (h2 + c) >>> 0;
    h3 = (h3 + d) >>> 0;
    h4 = (h4 + e) >>> 0;
    h5 = (h5 + f) >>> 0;
    h6 = (h6 + g) >>> 0;
    h7 = (h7 + h) >>> 0;
  }

  return [h0, h1, h2, h3, h4, h5, h6, h7]
    .map((v) => (v >>> 0).toString(16).padStart(8, '0'))
    .join('');
}

function isPlainRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function makeCacheControl(ttl: AnthropicCacheTtl): Record<string, unknown> {
  return ttl === '1h' ? { type: 'ephemeral', ttl: '1h' } : { type: 'ephemeral' };
}

function hasCacheControl(item: unknown): boolean {
  return isPlainRecord(item) && isPlainRecord(item.cache_control);
}

function detectVolatileSystemMarkers(system: unknown): string[] {
  let text = '';
  if (typeof system === 'string') {
    text = system;
  } else if (Array.isArray(system)) {
    const parts: string[] = [];
    for (const block of system) {
      if (isPlainRecord(block) && typeof block.text === 'string') {
        parts.push(block.text);
      }
    }
    text = parts.join('\n');
  }
  if (text.length === 0) return [];
  const found: string[] = [];
  for (const [marker, pattern] of VOLATILE_PATTERNS) {
    if (pattern.test(text)) {
      found.push(marker);
    }
  }
  return found;
}

type BreakpointLocation =
  | { section: 'tools'; index: number; cacheControl: Record<string, unknown> }
  | { section: 'system'; index: number; cacheControl: Record<string, unknown> }
  | { section: 'message_block'; msgIndex: number; blockIndex: number; cacheControl: Record<string, unknown> }
  | { section: 'message'; msgIndex: number; cacheControl: Record<string, unknown> };

function collectAnthropicBreakpoints(out: Record<string, unknown>): BreakpointLocation[] {
  const bps: BreakpointLocation[] = [];
  if (Array.isArray(out.tools)) {
    for (let i = 0; i < out.tools.length; i++) {
      const tool = out.tools[i];
      if (isPlainRecord(tool) && isPlainRecord(tool.cache_control)) {
        bps.push({ section: 'tools', index: i, cacheControl: tool.cache_control });
      }
    }
  }
  if (Array.isArray(out.system)) {
    for (let i = 0; i < out.system.length; i++) {
      const block = out.system[i];
      if (isPlainRecord(block) && isPlainRecord(block.cache_control)) {
        bps.push({ section: 'system', index: i, cacheControl: block.cache_control });
      }
    }
  }
  if (Array.isArray(out.messages)) {
    for (let mi = 0; mi < out.messages.length; mi++) {
      const msg = out.messages[mi];
      if (!isPlainRecord(msg)) continue;
      if (Array.isArray(msg.content)) {
        for (let bi = 0; bi < msg.content.length; bi++) {
          const block = msg.content[bi];
          if (isPlainRecord(block) && isPlainRecord(block.cache_control)) {
            bps.push({
              section: 'message_block',
              msgIndex: mi,
              blockIndex: bi,
              cacheControl: block.cache_control,
            });
          }
        }
      }
      if (isPlainRecord(msg.cache_control)) {
        bps.push({ section: 'message', msgIndex: mi, cacheControl: msg.cache_control });
      }
    }
  }
  return bps;
}

function updateAnthropicBreakpoint(
  out: Record<string, unknown>,
  loc: BreakpointLocation,
  nextCacheControl: Record<string, unknown> | null,
  cloned: {
    tools: boolean;
    system: boolean;
    messages: boolean;
    messageIndices: Set<number>;
  },
): void {
  if (loc.section === 'tools') {
    if (!cloned.tools) {
      out.tools = [...(out.tools as unknown[])];
      cloned.tools = true;
    }
    const toolsArr = out.tools as unknown[];
    const copy = { ...(toolsArr[loc.index] as Record<string, unknown>) };
    if (nextCacheControl === null) {
      delete copy.cache_control;
    } else {
      copy.cache_control = nextCacheControl;
    }
    toolsArr[loc.index] = copy;
    return;
  }

  if (loc.section === 'system') {
    if (!cloned.system) {
      out.system = [...(out.system as unknown[])];
      cloned.system = true;
    }
    const sysArr = out.system as unknown[];
    const copy = { ...(sysArr[loc.index] as Record<string, unknown>) };
    if (nextCacheControl === null) {
      delete copy.cache_control;
    } else {
      copy.cache_control = nextCacheControl;
    }
    sysArr[loc.index] = copy;
    return;
  }

  if (!cloned.messages) {
    out.messages = [...(out.messages as unknown[])];
    cloned.messages = true;
  }
  const msgsArr = out.messages as unknown[];
  if (!cloned.messageIndices.has(loc.msgIndex)) {
    const origMsg = msgsArr[loc.msgIndex] as Record<string, unknown>;
    const msgCopy: Record<string, unknown> = { ...origMsg };
    if (Array.isArray(origMsg.content)) {
      msgCopy.content = [...origMsg.content];
    }
    msgsArr[loc.msgIndex] = msgCopy;
    cloned.messageIndices.add(loc.msgIndex);
  }
  const msg = msgsArr[loc.msgIndex] as Record<string, unknown>;

  if (loc.section === 'message_block') {
    const contentArr = msg.content as unknown[];
    const blockCopy = { ...(contentArr[loc.blockIndex] as Record<string, unknown>) };
    if (nextCacheControl === null) {
      delete blockCopy.cache_control;
    } else {
      blockCopy.cache_control = nextCacheControl;
    }
    contentArr[loc.blockIndex] = blockCopy;
  } else {
    if (nextCacheControl === null) {
      delete msg.cache_control;
    } else {
      msg.cache_control = nextCacheControl;
    }
  }
}

/**
 * Pure, non-mutating cache-hygiene preprocessor for Anthropic Messages API
 * request parameters.
 *
 * - Deterministically canonicalizes `tools` (when `canonicalizeTools !== false`)
 *   while preserving any trailing `cache_control` breakpoint on `tools[last]`.
 * - Places `cache_control: { type: 'ephemeral', ...(ttl === '1h' ? { ttl: '1h' } : {}) }`
 *   on `tools[last]` (when `tools` is non-empty and lacks `cache_control`) and
 *   on `system[last]` (lifting a non-empty plain-string `system` to a text block
 *   array when `system` lacks `cache_control`).
 * - Enforces Anthropic's hard `<= 4` `cache_control` breakpoint cap (keeping the
 *   first 2 and last 2 in `tools -> system -> messages` order).
 * - Enforces Anthropic's monotonic `1h -> 5m` TTL ordering (promoting any earlier
 *   5m/default breakpoint that precedes a `1h` breakpoint to `ttl: '1h'`).
 * - Optionally inspects leading static `system` text for volatile cache-busting
 *   markers (`iso_date`, `uuid`, `current_time`, `request_id`, `session_id`).
 * - Never mutates the caller's input object or nested arrays/objects.
 */
export function prepareAnthropicCache<T extends object>(
  params: T,
  options: PrepareAnthropicCacheOptions = {},
): T {
  const ttl: AnthropicCacheTtl = options.ttl === '1h' ? '1h' : '5m';
  const shouldCanonicalizeTools = options.canonicalizeTools !== false;
  const shouldCacheTools = options.cacheTools !== false;
  const shouldCacheSystem = options.cacheSystem !== false;

  const src = params as Record<string, unknown>;
  const out: Record<string, unknown> = { ...src };
  const cloned = {
    tools: false,
    system: false,
    messages: false,
    messageIndices: new Set<number>(),
  };

  if (options.onVolatileWarning) {
    const markers = detectVolatileSystemMarkers(src.system);
    if (markers.length > 0) {
      options.onVolatileWarning(markers);
    }
  }

  // 1. Canonicalize tools (preserving any trailing cache_control on tools[last])
  //    and place cache_control on tools[last] when tools lack cache_control.
  if (Array.isArray(out.tools) && out.tools.length > 0) {
    let toolsArr: unknown[];
    if (shouldCanonicalizeTools) {
      const lastOrig = out.tools[out.tools.length - 1];
      let trailingMarker: Record<string, unknown> | null = null;
      let toSort: unknown[] = out.tools;
      if (isPlainRecord(lastOrig) && isPlainRecord(lastOrig.cache_control)) {
        trailingMarker = canonicalizeValue(lastOrig.cache_control) as Record<string, unknown>;
        const strippedLast = { ...lastOrig };
        delete strippedLast.cache_control;
        toSort = [...out.tools.slice(0, -1), strippedLast];
      }
      toolsArr = canonicalizeTools(toSort);
      if (trailingMarker !== null && toolsArr.length > 0) {
        const lastSorted = toolsArr[toolsArr.length - 1];
        if (isPlainRecord(lastSorted)) {
          toolsArr[toolsArr.length - 1] = {
            ...lastSorted,
            cache_control: trailingMarker,
          };
        }
      }
      out.tools = toolsArr;
      cloned.tools = true;
    } else {
      toolsArr = out.tools;
    }

    if (shouldCacheTools && !toolsArr.some(hasCacheControl)) {
      const last = toolsArr[toolsArr.length - 1];
      if (isPlainRecord(last)) {
        if (!cloned.tools) {
          toolsArr = [...toolsArr];
          out.tools = toolsArr;
          cloned.tools = true;
        }
        toolsArr[toolsArr.length - 1] = {
          ...last,
          cache_control: makeCacheControl(ttl),
        };
      }
    }
  }

  // 2. Place cache_control on system[last], safely lifting non-empty string system.
  if (shouldCacheSystem) {
    if (typeof out.system === 'string' && out.system.length > 0) {
      out.system = [
        {
          type: 'text',
          text: out.system,
          cache_control: makeCacheControl(ttl),
        },
      ];
      cloned.system = true;
    } else if (Array.isArray(out.system) && out.system.length > 0) {
      if (!out.system.some(hasCacheControl)) {
        const last = out.system[out.system.length - 1];
        if (isPlainRecord(last)) {
          const nextSystem = [...out.system];
          nextSystem[nextSystem.length - 1] = {
            ...last,
            cache_control: makeCacheControl(ttl),
          };
          out.system = nextSystem;
          cloned.system = true;
        }
      }
    }
  }

  // 3. Enforce Anthropic's <= 4 breakpoint cap (keep first 2 & last 2 in
  //    tools -> system -> messages order).
  let breakpoints = collectAnthropicBreakpoints(out);
  if (breakpoints.length > MAX_ANTHROPIC_CACHE_BREAKPOINTS) {
    const keepStart = 2;
    const keepEnd = breakpoints.length - 2;
    for (let i = keepStart; i < keepEnd; i++) {
      updateAnthropicBreakpoint(out, breakpoints[i]!, null, cloned);
    }
    breakpoints = [
      breakpoints[0]!,
      breakpoints[1]!,
      breakpoints[breakpoints.length - 2]!,
      breakpoints[breakpoints.length - 1]!,
    ];
  }

  // 4. Enforce monotonic 1h -> 5m TTL ordering across surviving breakpoints.
  let seen1h = false;
  for (let i = breakpoints.length - 1; i >= 0; i--) {
    const bp = breakpoints[i]!;
    if (bp.cacheControl.ttl === '1h') {
      seen1h = true;
    } else if (seen1h) {
      updateAnthropicBreakpoint(out, bp, { ...bp.cacheControl, ttl: '1h' }, cloned);
    }
  }

  return out as T;
}

function sanitizeCacheKeyPrefix(raw: string): string {
  const cleaned = raw
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9_-]+/g, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, 32);
  return cleaned.length > 0 ? cleaned : 'default';
}

function extractOpenAIStaticSystem(src: Record<string, unknown>): unknown[] {
  const list = Array.isArray(src.messages)
    ? src.messages
    : Array.isArray(src.input)
      ? src.input
      : null;
  if (!list) return [];
  const staticPrefix: unknown[] = [];
  for (const item of list) {
    if (!isPlainRecord(item)) break;
    const role = typeof item.role === 'string' ? item.role.toLowerCase() : '';
    if (role !== 'system' && role !== 'developer') break;
    staticPrefix.push(canonicalizeValue({ role, content: item.content ?? null }));
  }
  return staticPrefix;
}

type OpenAIStreamOptionsPolicy = 'auto' | 'chat' | 'responses';

function prepareOpenAICacheInternal<T extends object>(
  params: T,
  options: PrepareOpenAICacheOptions,
  streamOptionsPolicy: OpenAIStreamOptionsPolicy,
): T {
  const shouldCanonicalizeTools = options.canonicalizeTools !== false;
  const src = params as Record<string, unknown>;
  const out: Record<string, unknown> = { ...src };

  const canonicalToolsForHash = Array.isArray(src.tools) ? canonicalizeTools(src.tools) : [];
  if (Array.isArray(src.tools) && shouldCanonicalizeTools) {
    out.tools = canonicalToolsForHash;
  }

  const existingKey = typeof out.prompt_cache_key === 'string' ? out.prompt_cache_key.trim() : '';
  if (existingKey.length === 0) {
    const namespaceRaw = typeof options.namespace === 'string' ? options.namespace.trim() : '';
    const modelRaw = typeof src.model === 'string' ? src.model.trim() : '';
    const prefix =
      namespaceRaw.length > 0
        ? sanitizeCacheKeyPrefix(namespaceRaw)
        : modelRaw.length > 0
          ? sanitizeCacheKeyPrefix(modelRaw)
          : 'default';

    const seed = canonicalizeValue({
      instructions: typeof src.instructions === 'string' ? src.instructions : '',
      model: typeof src.model === 'string' ? src.model : '',
      namespace: namespaceRaw,
      system: extractOpenAIStaticSystem(src),
      tools: canonicalToolsForHash,
    });
    const digest12 = sha256Hex(JSON.stringify(seed)).slice(0, 12);
    out.prompt_cache_key = `tt-cache-${prefix}-${digest12}`;
  }

  if (options.retention === 'in_memory' || options.retention === '24h') {
    const existingRetention =
      typeof out.prompt_cache_retention === 'string' ? out.prompt_cache_retention.trim() : '';
    if (existingRetention.length === 0) {
      out.prompt_cache_retention = options.retention;
    }
  }

  const isResponsesPayload =
    !Array.isArray(src.messages) && (src.input !== undefined || src.instructions !== undefined);
  const shouldInjectStreamUsage =
    src.stream === true &&
    (streamOptionsPolicy === 'chat' || (streamOptionsPolicy === 'auto' && !isResponsesPayload));
  if (shouldInjectStreamUsage) {
    const existingStreamOpts = src.stream_options;
    if (isPlainRecord(existingStreamOpts)) {
      if (existingStreamOpts.include_usage !== false) {
        out.stream_options = { ...existingStreamOpts, include_usage: true };
      }
    } else if (existingStreamOpts === undefined || existingStreamOpts === null) {
      out.stream_options = { include_usage: true };
    }
  }

  return out as T;
}

/**
 * Pure, non-mutating cache-hygiene preprocessor for OpenAI Chat Completions and
 * Responses API request parameters.
 *
 * - Deterministically canonicalizes `tools` (when present and `canonicalizeTools !== false`).
 * - When `prompt_cache_key` is absent or blank, derives a deterministic stable key
 *   `tt-cache-<prefix>-<sha256_12>` hashed from the static system/developer prompt,
 *   Responses `instructions`, canonicalized tools, model, and optional `namespace`
 *   (byte-for-byte identical to Python's `prepare_openai_cache`).
 * - When `retention` (`'in_memory'` | `'24h'`) is provided and `prompt_cache_retention`
 *   is absent or blank, sets `prompt_cache_retention`.
 * - When `stream: true` on Chat Completions payloads, automatically sets
 *   `stream_options: { include_usage: true }` (preserving any other `stream_options`
 *   keys and respecting an explicit `include_usage: false`).
 * - Never mutates the caller's input object or nested arrays/objects.
 */
export function prepareOpenAICache<T extends object>(
  params: T,
  options: PrepareOpenAICacheOptions = {},
): T {
  return prepareOpenAICacheInternal(params, options, 'auto');
}

const DEFAULT_GEMINI_CACHE_TTL = '3600s';
const MAX_GEMINI_CACHE_TTL_SECONDS = 86400;
const MAX_GEMINI_CACHE_TTL = '86400s';
const GEMINI_TTL_PATTERN = /^(\d+(?:\.\d+)?)\s*(s|m|h|d)?$/i;

function extractGeminiInstructionText(node: unknown): string {
  if (typeof node === 'string') return node;
  if (Array.isArray(node)) {
    const parts: string[] = [];
    for (const item of node) {
      const t = extractGeminiInstructionText(item);
      if (t.length > 0) parts.push(t);
    }
    return parts.join('\n');
  }
  if (isPlainRecord(node)) {
    const parts: string[] = [];
    if (typeof node.text === 'string' && node.text.length > 0) {
      parts.push(node.text);
    }
    if (Array.isArray(node.parts)) {
      const sub = extractGeminiInstructionText(node.parts);
      if (sub.length > 0) parts.push(sub);
    }
    return parts.join('\n');
  }
  return '';
}

function detectVolatileGeminiInstructionMarkers(src: Record<string, unknown>): string[] {
  const candidates: unknown[] = [src.systemInstruction, src.system_instruction];
  if (isPlainRecord(src.config)) {
    candidates.push(src.config.systemInstruction, src.config.system_instruction);
  }
  const chunks: string[] = [];
  for (const cand of candidates) {
    const t = extractGeminiInstructionText(cand);
    if (t.length > 0) chunks.push(t);
  }
  const combined = chunks.join('\n');
  if (combined.length === 0) return [];
  const found: string[] = [];
  for (const [marker, pattern] of VOLATILE_PATTERNS) {
    if (pattern.test(combined)) {
      found.push(marker);
    }
  }
  return found;
}

function parseGeminiTtlSeconds(raw: unknown): number | null {
  if (typeof raw === 'number') {
    return Number.isFinite(raw) && raw > 0 ? raw : null;
  }
  if (typeof raw === 'string') {
    const trimmed = raw.trim();
    const m = GEMINI_TTL_PATTERN.exec(trimmed);
    if (!m) return null;
    const value = Number(m[1]);
    if (!Number.isFinite(value) || value <= 0) return null;
    const unit = (m[2] ?? 's').toLowerCase();
    const mult = unit === 'd' ? 86400 : unit === 'h' ? 3600 : unit === 'm' ? 60 : 1;
    const secs = value * mult;
    return Number.isFinite(secs) && secs > 0 ? secs : null;
  }
  return null;
}

function resolveGeminiCacheTtl(
  rawTtl: unknown,
  warnings: GeminiCacheWarning[],
): string {
  if (
    rawTtl === undefined ||
    rawTtl === null ||
    (typeof rawTtl === 'string' && rawTtl.trim() === '')
  ) {
    warnings.push({
      code: 'ttl_defaulted',
      message:
        'Gemini CachedContent TTL omitted; defaulted to "3600s" (1h) to avoid unbounded cache storage billing.',
      appliedTtl: DEFAULT_GEMINI_CACHE_TTL,
    });
    return DEFAULT_GEMINI_CACHE_TTL;
  }

  const seconds = parseGeminiTtlSeconds(rawTtl);
  if (seconds === null) {
    const orig = typeof rawTtl === 'string' || typeof rawTtl === 'number' ? rawTtl : String(rawTtl);
    warnings.push({
      code: 'ttl_invalid_defaulted',
      message: 'Invalid Gemini CachedContent TTL; defaulted to "3600s" (1h).',
      originalTtl: orig,
      appliedTtl: DEFAULT_GEMINI_CACHE_TTL,
    });
    return DEFAULT_GEMINI_CACHE_TTL;
  }

  const rounded = Math.max(1, Math.floor(seconds + 0.5));
  if (rounded > MAX_GEMINI_CACHE_TTL_SECONDS) {
    const orig = typeof rawTtl === 'string' || typeof rawTtl === 'number' ? rawTtl : String(rawTtl);
    warnings.push({
      code: 'ttl_clamped_max_24h',
      message:
        'Gemini CachedContent TTL exceeds 24h (86400s); clamped to "86400s" to cap storage costs.',
      originalTtl: orig,
      appliedTtl: MAX_GEMINI_CACHE_TTL,
    });
    return MAX_GEMINI_CACHE_TTL;
  }

  return `${rounded}s`;
}

/**
 * Pure, non-mutating cache-hygiene preprocessor for Google Gemini
 * (`@google/genai` SDK and Gemini REST API) payloads.
 *
 * - Deterministically canonicalizes `tools` / `functionDeclarations` /
 *   `function_declarations` (both top-level and inside `config`) with nested
 *   object keys sorted by Unicode code point (byte-for-byte identical to
 *   Python's `prepare_gemini_cache`).
 * - Detects volatile timestamps/dates, UUIDs, `current_time`, `request_id`,
 *   and `session_id` inside `systemInstruction` / `system_instruction`,
 *   reporting structured `warnings` and invoking `options.onVolatileWarning`.
 * - Optionally builds a safe `CachedContent` creation payload (`cachedContent`)
 *   with default `ttl: '3600s'`, emitting structured warnings if TTL is omitted
 *   or exceeds 24h (`'86400s'`, clamped).
 * - Never mutates the caller's input object or nested arrays/objects.
 */
export function prepareGeminiCache<T extends object>(
  payload: T,
  options: PrepareGeminiCacheOptions = {},
): PreparedGeminiCache<T> {
  const shouldCanonicalizeTools = options.canonicalizeTools !== false;
  const src = payload as Record<string, unknown>;
  const out: Record<string, unknown> = { ...src };
  const warnings: GeminiCacheWarning[] = [];

  if (shouldCanonicalizeTools) {
    if (Array.isArray(src.tools)) {
      out.tools = canonicalizeTools(src.tools);
    }
    if (Array.isArray(src.functionDeclarations)) {
      out.functionDeclarations = canonicalizeTools(src.functionDeclarations);
    }
    if (Array.isArray(src.function_declarations)) {
      out.function_declarations = canonicalizeTools(src.function_declarations);
    }
    if (isPlainRecord(src.config)) {
      const cfg = src.config;
      const hasTools = Array.isArray(cfg.tools);
      const hasDecls = Array.isArray(cfg.functionDeclarations);
      const hasSnakeDecls = Array.isArray(cfg.function_declarations);
      if (hasTools || hasDecls || hasSnakeDecls) {
        const nextCfg: Record<string, unknown> = { ...cfg };
        if (hasTools) {
          nextCfg.tools = canonicalizeTools(cfg.tools as unknown[]);
        }
        if (hasDecls) {
          nextCfg.functionDeclarations = canonicalizeTools(cfg.functionDeclarations as unknown[]);
        }
        if (hasSnakeDecls) {
          nextCfg.function_declarations = canonicalizeTools(cfg.function_declarations as unknown[]);
        }
        out.config = nextCfg;
      }
    }
  }

  const volatileMarkers = detectVolatileGeminiInstructionMarkers(src);
  if (volatileMarkers.length > 0) {
    warnings.push({
      code: 'volatile_system_instruction',
      message: `Volatile markers (${volatileMarkers.join(', ')}) detected in Gemini systemInstruction; move dynamic values into user contents to preserve prompt-cache hits.`,
      markers: [...volatileMarkers],
    });
    options.onVolatileWarning?.([...volatileMarkers]);
  }

  const shouldBuildCachedContent =
    options.buildCachedContent === true ||
    (options.buildCachedContent === undefined &&
      (options.ttl !== undefined || options.displayName !== undefined));

  let cachedContent: Record<string, unknown> | null = null;
  if (shouldBuildCachedContent) {
    const outCfg = isPlainRecord(out.config) ? out.config : null;
    const rawTtl = options.ttl ?? src.ttl ?? outCfg?.ttl;
    const appliedTtl = resolveGeminiCacheTtl(rawTtl, warnings);

    const draft: Record<string, unknown> = { ttl: appliedTtl };

    const modelVal =
      typeof options.model === 'string' && options.model.trim().length > 0
        ? options.model
        : typeof src.model === 'string' && src.model.trim().length > 0
          ? src.model
          : undefined;
    if (modelVal !== undefined) {
      draft.model = modelVal;
    }

    const displayNameVal =
      options.displayName ??
      (typeof src.displayName === 'string' ? src.displayName : undefined) ??
      (typeof src.display_name === 'string' ? src.display_name : undefined);
    if (typeof displayNameVal === 'string' && displayNameVal.trim().length > 0) {
      draft.displayName = displayNameVal;
    }

    const rawSystem =
      src.systemInstruction ??
      src.system_instruction ??
      outCfg?.systemInstruction ??
      outCfg?.system_instruction;
    if (typeof rawSystem === 'string' && rawSystem.length > 0) {
      draft.systemInstruction = { parts: [{ text: rawSystem }] };
    } else if (rawSystem !== undefined && rawSystem !== null) {
      draft.systemInstruction = canonicalizeValue(rawSystem);
    }

    const resolvedTools = Array.isArray(out.tools)
      ? out.tools
      : Array.isArray(outCfg?.tools)
        ? outCfg.tools
        : Array.isArray(out.functionDeclarations)
          ? [{ functionDeclarations: out.functionDeclarations }]
          : Array.isArray(out.function_declarations)
            ? [{ functionDeclarations: out.function_declarations }]
            : Array.isArray(outCfg?.functionDeclarations)
              ? [{ functionDeclarations: outCfg.functionDeclarations }]
              : Array.isArray(outCfg?.function_declarations)
                ? [{ functionDeclarations: outCfg.function_declarations }]
                : undefined;
    if (resolvedTools !== undefined) {
      draft.tools = shouldCanonicalizeTools
        ? canonicalizeTools(resolvedTools)
        : canonicalizeValue(resolvedTools);
    }

    const rawToolConfig =
      src.toolConfig ?? src.tool_config ?? outCfg?.toolConfig ?? outCfg?.tool_config;
    if (rawToolConfig !== undefined && rawToolConfig !== null) {
      draft.toolConfig = canonicalizeValue(rawToolConfig);
    }

    if (typeof src.contents === 'string' && src.contents.length > 0) {
      draft.contents = [{ role: 'user', parts: [{ text: src.contents }] }];
    } else if (src.contents !== undefined && src.contents !== null) {
      draft.contents = canonicalizeValue(src.contents);
    }

    cachedContent = canonicalizeValue(draft) as Record<string, unknown>;
  }

  return {
    payload: out as T,
    warnings,
    volatileMarkers,
    cachedContent,
  };
}

const EMPTY_CACHE_HEALTH: ProviderCacheHealth = {
  readTokens: null,
  writeTokens: null,
  status: null,
  savedUsd: null,
  hitRatio: null,
  isThrashing: false,
};

/**
 * Extract {@link ProviderCacheHealth} directly from a native provider `response.usage`
 * or `response.usageMetadata` object (zero TokenTrimmer Gateway required).
 *
 * Supports:
 * - Native Anthropic Messages API (`cache_read_input_tokens`, `cache_creation_input_tokens`,
 *   `cache_creation.{ephemeral_5m_input_tokens, ephemeral_1h_input_tokens}`, `input_tokens`)
 * - Native OpenAI Chat Completions (`prompt_tokens_details.cached_tokens`, `prompt_tokens`)
 * - Native OpenAI Responses API (`input_tokens_details.cached_tokens`, `input_tokens`)
 * - Native Google Gemini (`usageMetadata` / `usage_metadata`, `cachedContentTokenCount` /
 *   `cached_content_token_count`, `promptTokenCount` / `prompt_token_count`)
 *
 * Returns the exact same {@link ProviderCacheHealth} shape as
 * {@link extractProviderCacheHealth} so {@link warnOnCacheThrash} works out of the box.
 */
export function extractProviderCacheHealthFromUsage(usage: unknown): ProviderCacheHealth {
  if (usage === null || typeof usage !== 'object') {
    return { ...EMPTY_CACHE_HEALTH };
  }
  const u = usage as Record<string, unknown>;

  // 1. Anthropic native usage (explicit cache_read / cache_creation counts).
  const anthropicRead = parseNonNegSafeInt(u.cache_read_input_tokens);
  let anthropicWrite = parseNonNegSafeInt(u.cache_creation_input_tokens);
  if (anthropicWrite === null && isPlainRecord(u.cache_creation)) {
    const w5m = parseNonNegSafeInt(u.cache_creation.ephemeral_5m_input_tokens);
    const w1h = parseNonNegSafeInt(u.cache_creation.ephemeral_1h_input_tokens);
    if (w5m !== null || w1h !== null) {
      anthropicWrite = (w5m ?? 0) + (w1h ?? 0);
    }
  }
  if (anthropicRead !== null || anthropicWrite !== null) {
    return buildProviderCacheHealth(anthropicRead ?? 0, anthropicWrite ?? 0, null, null);
  }

  // 2. OpenAI Chat Completions (`prompt_tokens_details.cached_tokens`, `prompt_tokens`).
  if (isPlainRecord(u.prompt_tokens_details)) {
    const cached = parseNonNegSafeInt(u.prompt_tokens_details.cached_tokens);
    if (cached !== null) {
      const promptTokens = parseNonNegSafeInt(u.prompt_tokens);
      const base = buildProviderCacheHealth(cached, 0, null, null);
      if (promptTokens !== null && promptTokens > 0) {
        return { ...base, hitRatio: Math.min(1, cached / promptTokens) };
      }
      return base;
    }
  }

  // 3. OpenAI Responses API (`input_tokens_details.cached_tokens`, `input_tokens`).
  if (isPlainRecord(u.input_tokens_details)) {
    const cached = parseNonNegSafeInt(u.input_tokens_details.cached_tokens);
    if (cached !== null) {
      const inputTokens = parseNonNegSafeInt(u.input_tokens);
      const base = buildProviderCacheHealth(cached, 0, null, null);
      if (inputTokens !== null && inputTokens > 0) {
        return { ...base, hitRatio: Math.min(1, cached / inputTokens) };
      }
      return base;
    }
  }

  // 4. Google Gemini (`usageMetadata` / `usage_metadata`, both camelCase and snake_case).
  const geminiMeta = isPlainRecord(u.usageMetadata)
    ? u.usageMetadata
    : isPlainRecord(u.usage_metadata)
      ? u.usage_metadata
      : u;
  const geminiCached =
    parseNonNegSafeInt(geminiMeta.cachedContentTokenCount) ??
    parseNonNegSafeInt(geminiMeta.cached_content_token_count);
  if (geminiCached !== null) {
    const geminiPrompt =
      parseNonNegSafeInt(geminiMeta.promptTokenCount) ??
      parseNonNegSafeInt(geminiMeta.prompt_token_count);
    const base = buildProviderCacheHealth(geminiCached, 0, null, null);
    if (geminiPrompt !== null && geminiPrompt > 0) {
      return { ...base, hitRatio: Math.min(1, geminiCached / geminiPrompt) };
    }
    return base;
  }

  // 5. Flat `cached_tokens` fallback.
  const flatCached = parseNonNegSafeInt(u.cached_tokens);
  if (flatCached !== null) {
    const totalPrompt = parseNonNegSafeInt(u.prompt_tokens) ?? parseNonNegSafeInt(u.input_tokens);
    const base = buildProviderCacheHealth(flatCached, 0, null, null);
    if (totalPrompt !== null && totalPrompt > 0) {
      return { ...base, hitRatio: Math.min(1, flatCached / totalPrompt) };
    }
    return base;
  }

  return { ...EMPTY_CACHE_HEALTH };
}

interface UsageInspectConfig {
  warnOnCacheThrash?: boolean | WarnOnCacheThrashOptions;
  onCacheHealth?: (health: ProviderCacheHealth) => void;
}

type ProviderStreamMode = 'openai' | 'anthropic' | 'gemini';

function emitCacheHealthFromUsage(usage: unknown, config: UsageInspectConfig): void {
  const health = extractProviderCacheHealthFromUsage(usage);
  config.onCacheHealth?.(health);

  const warnOpt = config.warnOnCacheThrash ?? true;
  if (warnOpt === true) {
    warnOnCacheThrash(health);
  } else if (typeof warnOpt === 'object' && warnOpt !== null) {
    warnOnCacheThrash(health, warnOpt);
  }
}

function extractUsageObjectFromResponse(
  response: unknown,
  mode: ProviderStreamMode,
): Record<string, unknown> | null {
  if (!isPlainRecord(response)) return null;
  if (mode === 'gemini') {
    if (isPlainRecord(response.usageMetadata)) return response.usageMetadata;
    if (isPlainRecord(response.usage_metadata)) return response.usage_metadata;
    if (isPlainRecord(response.usage)) return response.usage;
    return null;
  }
  return isPlainRecord(response.usage) ? response.usage : null;
}

function inspectUsageResponse(
  response: unknown,
  config: UsageInspectConfig,
  mode: ProviderStreamMode,
): void {
  const usage = extractUsageObjectFromResponse(response, mode);
  if (usage === null) return;
  emitCacheHealthFromUsage(usage, config);
}

function mergeNonNegField(
  target: Record<string, unknown>,
  key: string,
  incoming: unknown,
): void {
  const parsed = parseNonNegSafeInt(incoming);
  if (parsed === null) return;
  const existing = parseNonNegSafeInt(target[key]);
  if (existing === null || parsed > 0 || existing === 0) {
    target[key] = parsed;
  }
}

class StreamCacheHealthObserver {
  private emitted = false;
  private hasUsage = false;
  private lastUsage: Record<string, unknown> | null = null;
  private readonly anthropicAcc: Record<string, unknown> = {};
  private readonly geminiAcc: Record<string, unknown> = {};

  constructor(
    private readonly mode: ProviderStreamMode,
    private readonly config: UsageInspectConfig,
  ) {}

  private mergeAnthropicUsage(usage: Record<string, unknown>): void {
    this.hasUsage = true;
    mergeNonNegField(this.anthropicAcc, 'input_tokens', usage.input_tokens);
    mergeNonNegField(this.anthropicAcc, 'output_tokens', usage.output_tokens);
    mergeNonNegField(this.anthropicAcc, 'cache_read_input_tokens', usage.cache_read_input_tokens);
    mergeNonNegField(
      this.anthropicAcc,
      'cache_creation_input_tokens',
      usage.cache_creation_input_tokens,
    );
    if (isPlainRecord(usage.cache_creation)) {
      const existing = isPlainRecord(this.anthropicAcc.cache_creation)
        ? this.anthropicAcc.cache_creation
        : {};
      mergeNonNegField(
        existing,
        'ephemeral_5m_input_tokens',
        usage.cache_creation.ephemeral_5m_input_tokens,
      );
      mergeNonNegField(
        existing,
        'ephemeral_1h_input_tokens',
        usage.cache_creation.ephemeral_1h_input_tokens,
      );
      if (Object.keys(existing).length > 0) {
        this.anthropicAcc.cache_creation = existing;
      }
    }
  }

  private mergeGeminiUsage(meta: Record<string, unknown>): void {
    this.hasUsage = true;
    mergeNonNegField(
      this.geminiAcc,
      'promptTokenCount',
      meta.promptTokenCount ?? meta.prompt_token_count,
    );
    mergeNonNegField(
      this.geminiAcc,
      'cachedContentTokenCount',
      meta.cachedContentTokenCount ?? meta.cached_content_token_count,
    );
    mergeNonNegField(
      this.geminiAcc,
      'candidatesTokenCount',
      meta.candidatesTokenCount ?? meta.candidates_token_count,
    );
    mergeNonNegField(
      this.geminiAcc,
      'totalTokenCount',
      meta.totalTokenCount ?? meta.total_token_count,
    );
  }

  observeChunk(chunk: unknown): void {
    if (!isPlainRecord(chunk)) return;

    if (this.mode === 'openai') {
      if (isPlainRecord(chunk.usage)) {
        this.lastUsage = chunk.usage;
        this.hasUsage = true;
        return;
      }
      if (isPlainRecord(chunk.response) && isPlainRecord(chunk.response.usage)) {
        this.lastUsage = chunk.response.usage;
        this.hasUsage = true;
      }
      return;
    }

    if (this.mode === 'anthropic') {
      if (chunk.type === 'message_start') {
        if (isPlainRecord(chunk.message) && isPlainRecord(chunk.message.usage)) {
          this.mergeAnthropicUsage(chunk.message.usage);
        }
        return;
      }
      if (chunk.type === 'message_delta') {
        if (isPlainRecord(chunk.usage)) {
          this.mergeAnthropicUsage(chunk.usage);
        }
        return;
      }
      if (isPlainRecord(chunk.message) && isPlainRecord(chunk.message.usage)) {
        this.mergeAnthropicUsage(chunk.message.usage);
      } else if (isPlainRecord(chunk.usage)) {
        this.mergeAnthropicUsage(chunk.usage);
      }
      return;
    }

    // Gemini streaming chunks carry `usageMetadata` or `usage_metadata`.
    const meta = isPlainRecord(chunk.usageMetadata)
      ? chunk.usageMetadata
      : isPlainRecord(chunk.usage_metadata)
        ? chunk.usage_metadata
        : null;
    if (meta !== null) {
      this.mergeGeminiUsage(meta);
    }
  }

  observeFinalMessage(message: unknown): void {
    if (this.emitted) return;
    const usage = extractUsageObjectFromResponse(message, this.mode);
    if (usage === null) return;
    this.emitted = true;
    emitCacheHealthFromUsage(usage, this.config);
  }

  finalize(): void {
    if (this.emitted || !this.hasUsage) return;
    this.emitted = true;
    const usage =
      this.mode === 'anthropic'
        ? this.anthropicAcc
        : this.mode === 'gemini'
          ? this.geminiAcc
          : this.lastUsage;
    if (usage !== null) {
      emitCacheHealthFromUsage(usage, this.config);
    }
  }
}

function isStreamLike(value: unknown, mode: ProviderStreamMode): value is object {
  if (
    value === null ||
    typeof value !== 'object' ||
    Array.isArray(value) ||
    value instanceof Map ||
    value instanceof Set ||
    value instanceof Date ||
    value instanceof RegExp
  ) {
    return false;
  }
  const obj = value as Record<PropertyKey, unknown>;
  if (typeof obj[Symbol.asyncIterator] === 'function') return true;
  if (typeof obj[Symbol.iterator] === 'function') return true;
  if (mode === 'anthropic' && typeof obj.finalMessage === 'function') return true;
  return false;
}

function wrapStreamObject(
  stream: object,
  config: UsageInspectConfig,
  mode: ProviderStreamMode,
): object {
  const observer = new StreamCacheHealthObserver(mode, config);

  return new Proxy(stream, {
    get(target, prop) {
      if (prop === Symbol.asyncIterator) {
        const origAsyncIter = Reflect.get(target, Symbol.asyncIterator, target);
        if (typeof origAsyncIter === 'function') {
          return function wrappedAsyncIterator(): AsyncIterator<unknown> {
            const inner = (origAsyncIter as () => AsyncIterator<unknown>).call(target);
            async function* observe(): AsyncGenerator<unknown, void, unknown> {
              let errored = false;
              try {
                while (true) {
                  const step = await inner.next();
                  if (step.done) break;
                  observer.observeChunk(step.value);
                  yield step.value;
                }
              } catch (err) {
                errored = true;
                throw err;
              } finally {
                if (!errored) {
                  observer.finalize();
                }
                if (typeof inner.return === 'function') {
                  try {
                    await inner.return();
                  } catch {
                    // Preserve caller flow if inner iterator has no cleanup.
                  }
                }
              }
            }
            return observe();
          };
        }
      }

      if (prop === Symbol.iterator) {
        const origIter = Reflect.get(target, Symbol.iterator, target);
        if (typeof origIter === 'function') {
          return function wrappedIterator(): Iterator<unknown> {
            const inner = (origIter as () => Iterator<unknown>).call(target);
            function* observe(): Generator<unknown, void, unknown> {
              let errored = false;
              try {
                while (true) {
                  const step = inner.next();
                  if (step.done) break;
                  observer.observeChunk(step.value);
                  yield step.value;
                }
              } catch (err) {
                errored = true;
                throw err;
              } finally {
                if (!errored) {
                  observer.finalize();
                }
                if (typeof inner.return === 'function') {
                  try {
                    inner.return();
                  } catch {
                    // Preserve caller flow if inner iterator has no cleanup.
                  }
                }
              }
            }
            return observe();
          };
        }
      }

      if (mode === 'anthropic' && prop === 'finalMessage') {
        const origFinal = Reflect.get(target, 'finalMessage', target);
        if (typeof origFinal === 'function') {
          return function wrappedFinalMessage(...args: unknown[]) {
            const res = (origFinal as (...a: unknown[]) => unknown).apply(target, args);
            if (
              res !== null &&
              (typeof res === 'object' || typeof res === 'function') &&
              typeof (res as { then?: unknown }).then === 'function'
            ) {
              return Promise.resolve(res as PromiseLike<unknown>).then((msg) => {
                observer.observeFinalMessage(msg);
                return msg;
              });
            }
            observer.observeFinalMessage(res);
            return res;
          };
        }
      }

      if (mode === 'anthropic' && prop === 'done') {
        const origDone = Reflect.get(target, 'done', target);
        if (typeof origDone === 'function') {
          return function wrappedDone(...args: unknown[]) {
            const res = (origDone as (...a: unknown[]) => unknown).apply(target, args);
            if (
              res !== null &&
              (typeof res === 'object' || typeof res === 'function') &&
              typeof (res as { then?: unknown }).then === 'function'
            ) {
              return Promise.resolve(res as PromiseLike<unknown>).then((val) => {
                observer.observeFinalMessage(Reflect.get(target, 'currentMessage', target));
                return val;
              });
            }
            observer.observeFinalMessage(Reflect.get(target, 'currentMessage', target));
            return res;
          };
        }
      }

      if (mode === 'anthropic' && prop === 'textStream') {
        const rawTextStream = Reflect.get(target, 'textStream', target);
        if (
          rawTextStream !== null &&
          typeof rawTextStream === 'object' &&
          typeof (rawTextStream as Record<PropertyKey, unknown>)[Symbol.asyncIterator] ===
            'function'
        ) {
          return new Proxy(rawTextStream as object, {
            get(tsTarget, tsProp) {
              if (tsProp === Symbol.asyncIterator) {
                const origIter = Reflect.get(tsTarget, Symbol.asyncIterator, tsTarget);
                if (typeof origIter === 'function') {
                  return function wrappedTextIter(): AsyncIterator<unknown> {
                    const inner = (origIter as () => AsyncIterator<unknown>).call(tsTarget);
                    async function* observeText(): AsyncGenerator<unknown, void, unknown> {
                      let errored = false;
                      try {
                        while (true) {
                          const step = await inner.next();
                          if (step.done) break;
                          yield step.value;
                        }
                      } catch (err) {
                        errored = true;
                        throw err;
                      } finally {
                        if (!errored) {
                          observer.observeFinalMessage(
                            Reflect.get(target, 'currentMessage', target),
                          );
                        }
                      }
                    }
                    return observeText();
                  };
                }
              }
              return forwardProperty(tsTarget, tsProp);
            },
          });
        }
        return rawTextStream;
      }

      return forwardProperty(target, prop);
    },
  });
}

function inspectOrWrapResponse(
  resolved: unknown,
  config: UsageInspectConfig,
  mode: ProviderStreamMode,
): unknown {
  if (isStreamLike(resolved, mode)) {
    return wrapStreamObject(resolved, config, mode);
  }
  inspectUsageResponse(resolved, config, mode);
  return resolved;
}

function wrapCreateResult(
  result: unknown,
  config: UsageInspectConfig,
  mode: ProviderStreamMode,
): unknown {
  if (result !== null && (typeof result === 'object' || typeof result === 'function')) {
    const maybeThen = (result as { then?: unknown }).then;
    if (typeof maybeThen === 'function') {
      const hasWithResponse =
        typeof (result as { withResponse?: unknown }).withResponse === 'function';
      const hasAsResponse = typeof (result as { asResponse?: unknown }).asResponse === 'function';
      if (!hasWithResponse && !hasAsResponse) {
        return Promise.resolve(result as PromiseLike<unknown>).then((resolved) =>
          inspectOrWrapResponse(resolved, config, mode),
        );
      }
      // Preserve lazy SDK APIPromise semantics (`.withResponse()`, `.asResponse()`)
      // without eagerly calling `.then()` or triggering double-inspection.
      let processed = false;
      let cachedOutput: unknown = undefined;
      const processOnce = (resolved: unknown): unknown => {
        if (processed) return cachedOutput;
        processed = true;
        cachedOutput = inspectOrWrapResponse(resolved, config, mode);
        return cachedOutput;
      };
      return new Proxy(result as object, {
        get(target, prop) {
          if (prop === 'then') {
            return (
              onFulfilled?: ((value: unknown) => unknown) | null,
              onRejected?: ((reason: unknown) => unknown) | null,
            ) =>
              (Reflect.get(target, 'then', target) as PromiseLike<unknown>['then']).call(
                target,
                (resolved) => {
                  const out = processOnce(resolved);
                  return onFulfilled ? onFulfilled(out) : out;
                },
                onRejected ?? undefined,
              );
          }
          if (prop === 'withResponse') {
            const orig = Reflect.get(target, 'withResponse', target);
            if (typeof orig === 'function') {
              return () =>
                Promise.resolve((orig as () => PromiseLike<unknown>).call(target)).then((res) => {
                  if (res !== null && typeof res === 'object' && 'data' in res) {
                    const data = (res as { data?: unknown }).data;
                    const out = processOnce(data);
                    if (out !== data) {
                      return { ...(res as Record<string, unknown>), data: out };
                    }
                  }
                  return res;
                });
            }
          }
          return forwardProperty(target, prop);
        },
      });
    }
  }
  return inspectOrWrapResponse(result, config, mode);
}

function forwardProperty(target: object, prop: string | symbol): unknown {
  const value = Reflect.get(target, prop, target);
  if (typeof value !== 'function') return value;
  const desc = Object.getOwnPropertyDescriptor(target, prop);
  if (desc && !desc.configurable && !desc.writable) {
    return value;
  }
  return value.bind(target);
}

function wrapCreateMethod(
  resource: object,
  prepare: (params: Record<string, unknown>) => Record<string, unknown>,
  inspectConfig: UsageInspectConfig,
  mode: ProviderStreamMode,
  interceptStreamMethod = false,
): object {
  return new Proxy(resource, {
    get(target, prop) {
      if (prop === 'create' || (interceptStreamMethod && prop === 'stream')) {
        const origMethod = Reflect.get(target, prop, target);
        if (typeof origMethod === 'function') {
          return function wrappedMethod(params: unknown, ...rest: unknown[]) {
            const prepared = isPlainRecord(params) ? prepare(params) : params;
            const raw = (origMethod as (...args: unknown[]) => unknown).apply(target, [
              prepared,
              ...rest,
            ]);
            return wrapCreateResult(raw, inspectConfig, mode);
          };
        }
      }
      return forwardProperty(target, prop);
    },
  });
}

/**
 * Lightweight, zero-dependency duck-typed wrapper around any official Anthropic
 * SDK client.
 *
 * Intercepts `client.messages.create(params, ...)` and `client.messages.stream(params, ...)`
 * (when present) to apply {@link prepareAnthropicCache} on outbound params and
 * inspect `response.usage` — on both non-streaming responses and streaming
 * iterators (`message_start.message.usage`, `message_delta.usage`, `finalMessage()`) —
 * via {@link extractProviderCacheHealthFromUsage} (invoking
 * {@link warnOnCacheThrash} and/or `onCacheHealth` without mutating yielded events).
 * All other properties and methods on `client` are preserved transparently.
 */
export function wrapAnthropic<T extends object>(
  client: T,
  options: WrapAnthropicOptions = {},
): T {
  const prepareOpts: PrepareAnthropicCacheOptions = {
    ttl: options.ttl,
    canonicalizeTools: options.canonicalizeTools,
    cacheTools: options.cacheTools,
    cacheSystem: options.cacheSystem,
    onVolatileWarning: options.onVolatileWarning,
  };
  const inspectConfig: UsageInspectConfig = {
    warnOnCacheThrash: options.warnOnCacheThrash,
    onCacheHealth: options.onCacheHealth,
  };

  let cachedRawMessages: unknown = undefined;
  let cachedWrappedMessages: object | undefined = undefined;

  return new Proxy(client, {
    get(target, prop) {
      if (prop === 'messages') {
        const rawMessages = Reflect.get(target, 'messages', target);
        if (rawMessages !== null && typeof rawMessages === 'object') {
          if (rawMessages !== cachedRawMessages) {
            cachedRawMessages = rawMessages;
            cachedWrappedMessages = wrapCreateMethod(
              rawMessages as object,
              (p) => prepareAnthropicCache(p, prepareOpts),
              inspectConfig,
              'anthropic',
              true,
            );
          }
          return cachedWrappedMessages;
        }
        return rawMessages;
      }
      return forwardProperty(target, prop);
    },
  });
}

/**
 * Lightweight, zero-dependency duck-typed wrapper around any official OpenAI
 * SDK client.
 *
 * Intercepts both `client.chat.completions.create(params, ...)` and
 * `client.responses.create(params, ...)` to apply {@link prepareOpenAICache} on
 * outbound params (including automatic `stream_options: { include_usage: true }`
 * for streaming Chat Completions unless explicitly disabled) and passively
 * inspect usage on both non-streaming responses and streaming iterators
 * (`chunk.usage` / Responses `response.completed` `event.response.usage`) via
 * {@link extractProviderCacheHealthFromUsage} (invoking {@link warnOnCacheThrash}
 * and/or `onCacheHealth` while yielding every chunk unmodified). All other
 * properties and methods on `client` are preserved transparently.
 */
export function wrapOpenAI<T extends object>(
  client: T,
  options: WrapOpenAIOptions = {},
): T {
  const prepareOpts: PrepareOpenAICacheOptions = {
    namespace: options.namespace,
    retention: options.retention,
    canonicalizeTools: options.canonicalizeTools,
  };
  const inspectConfig: UsageInspectConfig = {
    warnOnCacheThrash: options.warnOnCacheThrash,
    onCacheHealth: options.onCacheHealth,
  };

  let cachedRawChat: unknown = undefined;
  let cachedWrappedChat: object | undefined = undefined;
  let cachedRawResponses: unknown = undefined;
  let cachedWrappedResponses: object | undefined = undefined;

  return new Proxy(client, {
    get(target, prop) {
      if (prop === 'chat') {
        const rawChat = Reflect.get(target, 'chat', target);
        if (rawChat !== null && typeof rawChat === 'object') {
          if (rawChat !== cachedRawChat) {
            cachedRawChat = rawChat;
            let cachedRawCompletions: unknown = undefined;
            let cachedWrappedCompletions: object | undefined = undefined;
            cachedWrappedChat = new Proxy(rawChat as object, {
              get(chatTarget, chatProp) {
                if (chatProp === 'completions') {
                  const rawCompletions = Reflect.get(chatTarget, 'completions', chatTarget);
                  if (rawCompletions !== null && typeof rawCompletions === 'object') {
                    if (rawCompletions !== cachedRawCompletions) {
                      cachedRawCompletions = rawCompletions;
                      cachedWrappedCompletions = wrapCreateMethod(
                        rawCompletions as object,
                        (p) => prepareOpenAICacheInternal(p, prepareOpts, 'chat'),
                        inspectConfig,
                        'openai',
                      );
                    }
                    return cachedWrappedCompletions;
                  }
                  return rawCompletions;
                }
                return forwardProperty(chatTarget, chatProp);
              },
            });
          }
          return cachedWrappedChat;
        }
        return rawChat;
      }

      if (prop === 'responses') {
        const rawResponses = Reflect.get(target, 'responses', target);
        if (rawResponses !== null && typeof rawResponses === 'object') {
          if (rawResponses !== cachedRawResponses) {
            cachedRawResponses = rawResponses;
            cachedWrappedResponses = wrapCreateMethod(
              rawResponses as object,
              (p) => prepareOpenAICacheInternal(p, prepareOpts, 'responses'),
              inspectConfig,
              'openai',
            );
          }
          return cachedWrappedResponses;
        }
        return rawResponses;
      }

      return forwardProperty(target, prop);
    },
  });
}

/**
 * Lightweight, zero-dependency duck-typed wrapper around any official Google
 * Gemini `@google/genai` SDK client.
 *
 * Intercepts `client.models.generateContent(...)` and
 * `client.models.generateContentStream(...)` to:
 * - Apply {@link prepareGeminiCache} on outbound parameters (deterministically
 *   canonicalizing `tools` / `functionDeclarations` when `canonicalizeTools !== false`,
 *   and invoking `onVolatileWarning` if volatile markers appear in
 *   `systemInstruction` / `system_instruction`) without mutating caller inputs;
 * - Extract prompt-cache health from `response.usageMetadata` / streaming
 *   `chunk.usageMetadata` via {@link extractProviderCacheHealthFromUsage} and
 *   feed `onCacheHealth` / {@link warnOnCacheThrash} while returning responses
 *   and stream chunks completely unmodified.
 *
 * All other properties and methods on `client` are preserved transparently.
 */
export function wrapGemini<T extends object>(
  client: T,
  options: WrapGeminiOptions = {},
): T {
  const prepareOpts: PrepareGeminiCacheOptions = {
    canonicalizeTools: options.canonicalizeTools,
    onVolatileWarning: options.onVolatileWarning,
    buildCachedContent: false,
  };
  const inspectConfig: UsageInspectConfig = {
    warnOnCacheThrash: options.warnOnCacheThrash,
    onCacheHealth: options.onCacheHealth,
  };

  let cachedRawModels: unknown = undefined;
  let cachedWrappedModels: object | undefined = undefined;

  return new Proxy(client, {
    get(target, prop) {
      if (prop === 'models') {
        const rawModels = Reflect.get(target, 'models', target);
        if (rawModels !== null && typeof rawModels === 'object') {
          if (rawModels !== cachedRawModels) {
            cachedRawModels = rawModels;
            cachedWrappedModels = new Proxy(rawModels as object, {
              get(modelsTarget, modelsProp) {
                if (
                  modelsProp === 'generateContent' ||
                  modelsProp === 'generateContentStream'
                ) {
                  const orig = Reflect.get(modelsTarget, modelsProp, modelsTarget);
                  if (typeof orig === 'function') {
                    return function wrappedGeminiMethod(params: unknown, ...rest: unknown[]) {
                      const prepared = isPlainRecord(params)
                        ? prepareGeminiCache(params, prepareOpts).payload
                        : params;
                      const raw = (orig as (...a: unknown[]) => unknown).apply(
                        modelsTarget,
                        [prepared, ...rest],
                      );
                      return wrapCreateResult(raw, inspectConfig, 'gemini');
                    };
                  }
                }
                return forwardProperty(modelsTarget, modelsProp);
              },
            });
          }
          return cachedWrappedModels;
        }
        return rawModels;
      }
      return forwardProperty(target, prop);
    },
  });
}
