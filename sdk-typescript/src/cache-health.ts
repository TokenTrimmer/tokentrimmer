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
   * Emit warnings when provider cache thrashing is detected on non-streaming
   * responses. Pass `true` (default) for default `console.warn` warnings,
   * `false` to disable, or a {@link WarnOnCacheThrashOptions} object.
   */
  warnOnCacheThrash?: boolean | WarnOnCacheThrashOptions;
  /** Optional callback invoked with extracted {@link ProviderCacheHealth} on non-streaming responses carrying `.usage`. */
  onCacheHealth?: (health: ProviderCacheHealth) => void;
}

/** Options controlling {@link wrapOpenAI}. */
export interface WrapOpenAIOptions extends PrepareOpenAICacheOptions {
  /**
   * Emit warnings when provider cache thrashing is detected on non-streaming
   * responses. Pass `true` (default) for default `console.warn` warnings,
   * `false` to disable, or a {@link WarnOnCacheThrashOptions} object.
   */
  warnOnCacheThrash?: boolean | WarnOnCacheThrashOptions;
  /** Optional callback invoked with extracted {@link ProviderCacheHealth} on non-streaming responses carrying `.usage`. */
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
 * - Never mutates the caller's input object or nested arrays/objects.
 */
export function prepareOpenAICache<T extends object>(
  params: T,
  options: PrepareOpenAICacheOptions = {},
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

  return out as T;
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
 * object (zero TokenTrimmer Gateway required).
 *
 * Supports:
 * - Native Anthropic Messages API (`cache_read_input_tokens`, `cache_creation_input_tokens`,
 *   `cache_creation.{ephemeral_5m_input_tokens, ephemeral_1h_input_tokens}`, `input_tokens`)
 * - Native OpenAI Chat Completions (`prompt_tokens_details.cached_tokens`, `prompt_tokens`)
 * - Native OpenAI Responses API (`input_tokens_details.cached_tokens`, `input_tokens`)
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

  // 4. Flat `cached_tokens` fallback.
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

function inspectUsageResponse(response: unknown, config: UsageInspectConfig): void {
  if (response === null || typeof response !== 'object') return;
  const usage = (response as { usage?: unknown }).usage;
  if (usage === null || usage === undefined || typeof usage !== 'object') return;

  const health = extractProviderCacheHealthFromUsage(usage);
  config.onCacheHealth?.(health);

  const warnOpt = config.warnOnCacheThrash ?? true;
  if (warnOpt === true) {
    warnOnCacheThrash(health);
  } else if (typeof warnOpt === 'object' && warnOpt !== null) {
    warnOnCacheThrash(health, warnOpt);
  }
}

function wrapCreateResult(result: unknown, config: UsageInspectConfig): unknown {
  if (result !== null && (typeof result === 'object' || typeof result === 'function')) {
    const maybeThen = (result as { then?: unknown }).then;
    if (typeof maybeThen === 'function') {
      const hasWithResponse = typeof (result as { withResponse?: unknown }).withResponse === 'function';
      const hasAsResponse = typeof (result as { asResponse?: unknown }).asResponse === 'function';
      if (!hasWithResponse && !hasAsResponse) {
        return Promise.resolve(result as PromiseLike<unknown>).then((resolved) => {
          inspectUsageResponse(resolved, config);
          return resolved;
        });
      }
      // Preserve lazy SDK APIPromise semantics (`.withResponse()`, `.asResponse()`)
      // without eagerly calling `.then()` or triggering double-inspection.
      let inspected = false;
      const inspectOnce = (resolved: unknown): void => {
        if (inspected) return;
        inspected = true;
        inspectUsageResponse(resolved, config);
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
                  inspectOnce(resolved);
                  return onFulfilled ? onFulfilled(resolved) : resolved;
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
                    inspectOnce((res as { data?: unknown }).data);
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
  inspectUsageResponse(result, config);
  return result;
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
): object {
  return new Proxy(resource, {
    get(target, prop) {
      if (prop === 'create') {
        const origCreate = Reflect.get(target, 'create', target);
        if (typeof origCreate === 'function') {
          return function wrappedCreate(params: unknown, ...rest: unknown[]) {
            const prepared = isPlainRecord(params) ? prepare(params) : params;
            const raw = (origCreate as (...args: unknown[]) => unknown).apply(target, [
              prepared,
              ...rest,
            ]);
            return wrapCreateResult(raw, inspectConfig);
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
 * Intercepts `client.messages.create(params, ...)` to apply
 * {@link prepareAnthropicCache} on outbound params and inspect `response.usage`
 * via {@link extractProviderCacheHealthFromUsage} (invoking
 * {@link warnOnCacheThrash} and/or `onCacheHealth`, while safely no-oping on
 * streaming responses without `.usage`). All other properties and methods on
 * `client` are preserved transparently.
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
 * outbound params and inspect `response.usage` via
 * {@link extractProviderCacheHealthFromUsage} (invoking {@link warnOnCacheThrash}
 * and/or `onCacheHealth`, while safely no-oping on streaming responses without
 * `.usage`). All other properties and methods on `client` are preserved
 * transparently.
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
                        (p) => prepareOpenAICache(p, prepareOpts),
                        inspectConfig,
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
              (p) => prepareOpenAICache(p, prepareOpts),
              inspectConfig,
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
