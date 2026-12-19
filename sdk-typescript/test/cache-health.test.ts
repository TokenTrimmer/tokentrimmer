import { createHash } from 'node:crypto';
import { describe, expect, it, vi } from 'vitest';
import type { ChatCompletionTool } from 'openai/resources/chat/completions';
import {
  TokenTrimmer,
  canonicalizeTools,
  classifyProviderCacheStatus,
  extractProviderCacheHealth,
  extractProviderCacheHealthFromUsage,
  metaFromHeaders,
  prepareAnthropicCache,
  prepareOpenAICache,
  prepareGeminiCache,
  providerCacheHealthFromStream,
  warnOnCacheThrash,
  wrapAnthropic,
  wrapOpenAI,
  wrapGemini,
  type CacheThrashWarning,
  type GeminiCacheWarning,
  type ProviderCacheHealth,
} from '../src/index.js';
import {
  extractProviderCacheHealthFromUsage as standaloneExtractFromUsage,
  prepareAnthropicCache as standalonePrepareAnthropicCache,
  prepareOpenAICache as standalonePrepareOpenAICache,
  prepareGeminiCache as standalonePrepareGeminiCache,
  wrapAnthropic as standaloneWrapAnthropic,
  wrapOpenAI as standaloneWrapOpenAI,
  wrapGemini as standaloneWrapGemini,
} from '../src/cache-health.js';

const COMPLETION_BODY = {
  id: 'chatcmpl-cache-1',
  object: 'chat.completion',
  created: 1,
  model: 'claude-sonnet-4-5',
  choices: [
    { index: 0, message: { role: 'assistant', content: 'ok' }, finish_reason: 'stop' },
  ],
  usage: { prompt_tokens: 10000, completion_tokens: 50, total_tokens: 10050 },
};

function makeSse(usagePayload: Record<string, unknown>): string {
  return (
    'data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,' +
    '"model":"claude-sonnet-4-5","choices":[{"index":0,"delta":{"content":"hi"},' +
    '"finish_reason":null}]}\n\n' +
    'data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,' +
    '"model":"claude-sonnet-4-5","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\n' +
    `event: tokentrimmer.usage\ndata: ${JSON.stringify(usagePayload)}\n\n` +
    'data: [DONE]\n\n'
  );
}

function stubFetch(opts: { headers?: Record<string, string>; sse?: string } = {}) {
  const calls: Array<{ url: string; init: RequestInit }> = [];
  const fetchImpl = async (url: string | URL | Request, init: RequestInit = {}) => {
    calls.push({ url: String(url), init });
    if (opts.sse !== undefined) {
      return new Response(opts.sse, {
        status: 200,
        headers: { 'content-type': 'text/event-stream' },
      });
    }
    return new Response(JSON.stringify(COMPLETION_BODY), {
      status: 200,
      headers: { 'content-type': 'application/json', ...(opts.headers ?? {}) },
    });
  };
  return { calls, fetchImpl: fetchImpl as unknown as typeof fetch };
}

describe('classifyProviderCacheStatus', () => {
  it('matches Gateway semantics across all 5 branches', () => {
    expect(classifyProviderCacheStatus(0, 0)).toBeNull();
    expect(classifyProviderCacheStatus(8192, 0)).toBe('hit');
    expect(classifyProviderCacheStatus(0, 4096)).toBe('write');
    expect(classifyProviderCacheStatus(4096, 4096)).toBe('hit-and-write');
    expect(classifyProviderCacheStatus(8192, 2048)).toBe('hit-and-write');
    expect(classifyProviderCacheStatus(1024, 8192)).toBe('thrash');
    expect(classifyProviderCacheStatus(4095, 4096)).toBe('thrash');
  });

  it('rejects negative and non-finite inputs safely', () => {
    expect(classifyProviderCacheStatus(-1, 0)).toBeNull();
    expect(classifyProviderCacheStatus(0, -10)).toBeNull();
    expect(classifyProviderCacheStatus(-5, -5)).toBeNull();
    expect(classifyProviderCacheStatus(NaN, 100)).toBeNull();
    expect(classifyProviderCacheStatus(100, NaN)).toBeNull();
    expect(classifyProviderCacheStatus(Infinity, 0)).toBeNull();
    expect(classifyProviderCacheStatus(0, -Infinity)).toBeNull();
    expect(classifyProviderCacheStatus('100' as unknown as number, 0)).toBeNull();
  });
});

describe('extractProviderCacheHealth', () => {
  it('extracts all fields from a Headers instance', () => {
    const headers = new Headers({
      'X-TokenTrimmer-Provider-Cache-Read-Tokens': '8000',
      'X-TokenTrimmer-Provider-Cache-Write-Tokens': '2000',
      'X-TokenTrimmer-Provider-Cache-Status': 'hit-and-write',
      'X-TokenTrimmer-Provider-Cache-Saved-Usd': '0.0185',
    });
    const health = extractProviderCacheHealth(headers);
    expect(health).toEqual({
      readTokens: 8000,
      writeTokens: 2000,
      status: 'hit-and-write',
      savedUsd: 0.0185,
      hitRatio: 0.8,
      isThrashing: false,
    });
  });

  it('extracts from mixed-case plain object records', () => {
    const health = extractProviderCacheHealth({
      'X-TokenTrimmer-Provider-Cache-Read-Tokens': '1000',
      'x-TOKENTRIMMER-provider-cache-write-tokens': '9000',
      'X-TOKENTRIMMER-PROVIDER-CACHE-STATUS': 'THRASH',
      'X-TokenTrimmer-Provider-Cache-Saved-Usd': '0.0012',
    });
    expect(health).toEqual({
      readTokens: 1000,
      writeTokens: 9000,
      status: 'thrash',
      savedUsd: 0.0012,
      hitRatio: 0.1,
      isThrashing: true,
    });
  });

  it('extracts from [key, value][] header pair arrays (case-insensitive)', () => {
    const health = extractProviderCacheHealth([
      ['Content-Type', 'application/json'],
      ['X-TokenTrimmer-Provider-Cache-Read-Tokens', '12000'],
      ['x-tokentrimmer-provider-cache-write-tokens', '0'],
      ['X-TokenTrimmer-Provider-Cache-Status', 'hit'],
      ['x-tokentrimmer-provider-cache-saved-usd', '0.032'],
    ]);
    expect(health).toEqual({
      readTokens: 12000,
      writeTokens: 0,
      status: 'hit',
      savedUsd: 0.032,
      hitRatio: 1,
      isThrashing: false,
    });
  });

  it('falls back to classifyProviderCacheStatus when status header is absent or invalid', () => {
    const omitted = extractProviderCacheHealth({
      'x-tokentrimmer-provider-cache-read-tokens': '500',
      'x-tokentrimmer-provider-cache-write-tokens': '4500',
    });
    expect(omitted.status).toBe('thrash');
    expect(omitted.isThrashing).toBe(true);
    expect(omitted.hitRatio).toBeCloseTo(0.1, 10);

    const invalidStatus = extractProviderCacheHealth({
      'x-tokentrimmer-provider-cache-read-tokens': '5000',
      'x-tokentrimmer-provider-cache-write-tokens': '0',
      'x-tokentrimmer-provider-cache-status': 'bogus-status',
    });
    expect(invalidStatus.status).toBe('hit');
    expect(invalidStatus.isThrashing).toBe(false);
    expect(invalidStatus.hitRatio).toBe(1);
  });

  it('returns null fields cleanly when headers are missing or malformed', () => {
    expect(extractProviderCacheHealth(null)).toEqual({
      readTokens: null,
      writeTokens: null,
      status: null,
      savedUsd: null,
      hitRatio: null,
      isThrashing: false,
    });

    expect(extractProviderCacheHealth({})).toEqual({
      readTokens: null,
      writeTokens: null,
      status: null,
      savedUsd: null,
      hitRatio: null,
      isThrashing: false,
    });

    const malformed = extractProviderCacheHealth({
      'x-tokentrimmer-provider-cache-read-tokens': '-100',
      'x-tokentrimmer-provider-cache-write-tokens': '12.5',
      'x-tokentrimmer-provider-cache-status': 'invalid',
      'x-tokentrimmer-provider-cache-saved-usd': '-0.5',
    });
    expect(malformed).toEqual({
      readTokens: null,
      writeTokens: null,
      status: null,
      savedUsd: null,
      hitRatio: null,
      isThrashing: false,
    });

    const zeroTokens = extractProviderCacheHealth({
      'x-tokentrimmer-provider-cache-read-tokens': '0',
      'x-tokentrimmer-provider-cache-write-tokens': '0',
      'x-tokentrimmer-provider-cache-saved-usd': '0',
    });
    expect(zeroTokens).toEqual({
      readTokens: 0,
      writeTokens: 0,
      status: null,
      savedUsd: 0,
      hitRatio: null,
      isThrashing: false,
    });
  });
});

describe('providerCacheHealthFromStream', () => {
  it('extracts hit and thrash health from stream cost objects', () => {
    const hit = providerCacheHealthFromStream({
      providerCacheReadTokens: 16000,
      providerCacheWriteTokens: 0,
      providerCacheStatus: 'hit',
      providerCacheSavedUsd: 0.045,
    });
    expect(hit).toEqual({
      readTokens: 16000,
      writeTokens: 0,
      status: 'hit',
      savedUsd: 0.045,
      hitRatio: 1,
      isThrashing: false,
    });

    const thrash = providerCacheHealthFromStream({
      providerCacheReadTokens: 1000,
      providerCacheWriteTokens: 9000,
      providerCacheStatus: 'thrash',
      providerCacheSavedUsd: 0.001,
    });
    expect(thrash).toEqual({
      readTokens: 1000,
      writeTokens: 9000,
      status: 'thrash',
      savedUsd: 0.001,
      hitRatio: 0.1,
      isThrashing: true,
    });
  });

  it('handles null, undefined, and empty inputs cleanly', () => {
    const expectedEmpty: ProviderCacheHealth = {
      readTokens: null,
      writeTokens: null,
      status: null,
      savedUsd: null,
      hitRatio: null,
      isThrashing: false,
    };
    expect(providerCacheHealthFromStream(null)).toEqual(expectedEmpty);
    expect(providerCacheHealthFromStream(undefined)).toEqual(expectedEmpty);
    expect(providerCacheHealthFromStream({})).toEqual(expectedEmpty);
  });
});

describe('warnOnCacheThrash', () => {
  const thrashHealth = extractProviderCacheHealth({
    'x-tokentrimmer-provider-cache-read-tokens': '1000',
    'x-tokentrimmer-provider-cache-write-tokens': '9000',
    'x-tokentrimmer-provider-cache-status': 'thrash',
  });

  const hitHealth = extractProviderCacheHealth({
    'x-tokentrimmer-provider-cache-read-tokens': '9000',
    'x-tokentrimmer-provider-cache-write-tokens': '0',
    'x-tokentrimmer-provider-cache-status': 'hit',
  });

  const coldWriteHealth = extractProviderCacheHealth({
    'x-tokentrimmer-provider-cache-read-tokens': '0',
    'x-tokentrimmer-provider-cache-write-tokens': '6000',
    'x-tokentrimmer-provider-cache-status': 'write',
  });

  it('fires on thrash with actionable remediation and invokes custom onWarning + context', () => {
    const warnings: CacheThrashWarning[] = [];
    const emitted = warnOnCacheThrash(thrashHealth, {
      context: 'coding-agent',
      onWarning: (w) => warnings.push(w),
    });

    expect(emitted).not.toBeNull();
    expect(warnings).toHaveLength(1);
    expect(warnings[0]).toBe(emitted);
    expect(emitted!.status).toBe('thrash');
    expect(emitted!.readTokens).toBe(1000);
    expect(emitted!.writeTokens).toBe(9000);
    expect(emitted!.hitRatio).toBeCloseTo(0.1, 10);
    expect(emitted!.message).toContain('[TokenTrimmer:coding-agent]');
    expect(emitted!.message).toContain('9000');
    expect(emitted!.message).toContain('1000');
    expect(emitted!.remediation).toContain('canonicalizeTools()');
    expect(emitted!.remediation).toContain('timestamps');
    expect(emitted!.remediation).toContain('UUIDs');
    expect(emitted!.remediation).toContain('tt-inspect --fix');
  });

  it('defaults to console.warn when no onWarning callback is provided', () => {
    const spy = vi.spyOn(console, 'warn').mockImplementation(() => {});
    try {
      const emitted = warnOnCacheThrash(thrashHealth);
      expect(emitted).not.toBeNull();
      expect(spy).toHaveBeenCalledTimes(1);
      expect(spy).toHaveBeenCalledWith(emitted!.message);
    } finally {
      spy.mockRestore();
    }
  });

  it('stays silent on hit, cold write by default, and unmeasured health', () => {
    const onWarning = vi.fn();
    expect(warnOnCacheThrash(hitHealth, { onWarning })).toBeNull();
    expect(warnOnCacheThrash(coldWriteHealth, { onWarning })).toBeNull();
    expect(warnOnCacheThrash(extractProviderCacheHealth({}), { onWarning })).toBeNull();
    expect(onWarning).not.toHaveBeenCalled();
  });

  it('warns on cold write when warnOnColdWrite is true and meets minWriteTokens', () => {
    const onWarning = vi.fn();

    // Below threshold -> silent
    const smallWrite = extractProviderCacheHealth({
      'x-tokentrimmer-provider-cache-read-tokens': '0',
      'x-tokentrimmer-provider-cache-write-tokens': '2048',
      'x-tokentrimmer-provider-cache-status': 'write',
    });
    expect(
      warnOnCacheThrash(smallWrite, { warnOnColdWrite: true, onWarning }),
    ).toBeNull();
    expect(onWarning).not.toHaveBeenCalled();

    // Meets default threshold (4096) -> fires
    const warning = warnOnCacheThrash(coldWriteHealth, {
      warnOnColdWrite: true,
      onWarning,
    });
    expect(warning).not.toBeNull();
    expect(warning!.status).toBe('write');
    expect(warning!.writeTokens).toBe(6000);
    expect(warning!.readTokens).toBe(0);
    expect(onWarning).toHaveBeenCalledTimes(1);

    // Custom minWriteTokens threshold -> fires for smallWrite
    const customWarning = warnOnCacheThrash(smallWrite, {
      warnOnColdWrite: true,
      minWriteTokens: 1024,
      onWarning,
    });
    expect(customWarning).not.toBeNull();
    expect(onWarning).toHaveBeenCalledTimes(2);
  });
});

describe('canonicalizeTools', () => {
  it('produces identical JSON for shuffled OpenAI tool arrays and nested schema keys', () => {
    const orderA = [
      {
        type: 'function',
        function: {
          parameters: {
            required: ['path', 'encoding'],
            properties: {
              encoding: { enum: ['utf8', 'ascii', 'base64'], type: 'string' },
              path: { type: 'string', description: 'File path' },
            },
            type: 'object',
          },
          name: 'read_file',
          description: 'Read a file from disk',
        },
      },
      {
        type: 'function',
        function: {
          name: 'apply_patch',
          description: 'Apply a unified diff',
          parameters: {
            type: 'object',
            properties: {
              dry_run: { default: false, type: 'boolean' },
              diff: { type: 'string' },
            },
            required: ['diff'],
          },
        },
      },
    ];

    const orderB = [
      {
        function: {
          description: 'Apply a unified diff',
          name: 'apply_patch',
          parameters: {
            properties: {
              diff: { type: 'string' },
              dry_run: { type: 'boolean', default: false },
            },
            required: ['diff'],
            type: 'object',
          },
        },
        type: 'function',
      },
      {
        function: {
          description: 'Read a file from disk',
          name: 'read_file',
          parameters: {
            type: 'object',
            properties: {
              path: { description: 'File path', type: 'string' },
              encoding: { type: 'string', enum: ['utf8', 'ascii', 'base64'] },
            },
            required: ['path', 'encoding'],
          },
        },
        type: 'function',
      },
    ];

    const canonA = canonicalizeTools(orderA);
    const canonB = canonicalizeTools(orderB);

    expect(JSON.stringify(canonA)).toBe(JSON.stringify(canonB));
    // Sorted alphabetically by function.name
    expect((canonA[0] as { function: { name: string } }).function.name).toBe('apply_patch');
    expect((canonA[1] as { function: { name: string } }).function.name).toBe('read_file');
    // Preserves nested array order verbatim (`required` and `enum` NOT re-sorted!)
    const readParams = (canonA[1] as { function: { parameters: { required: string[]; properties: { encoding: { enum: string[] } } } } }).function.parameters;
    expect(readParams.required).toEqual(['path', 'encoding']);
    expect(readParams.properties.encoding.enum).toEqual(['utf8', 'ascii', 'base64']);
  });

  it('produces identical JSON for shuffled Anthropic tool definitions', () => {
    const anthropicA = [
      {
        input_schema: {
          required: ['query', 'limit'],
          properties: {
            limit: { type: 'integer', minimum: 1 },
            query: { type: 'string' },
          },
          type: 'object',
        },
        description: 'Search docs',
        name: 'search_docs',
      },
      {
        name: 'bash',
        description: 'Run a shell command',
        input_schema: {
          type: 'object',
          properties: { cmd: { type: 'string' } },
          required: ['cmd'],
        },
      },
    ];

    const anthropicB = [
      {
        description: 'Run a shell command',
        input_schema: {
          properties: { cmd: { type: 'string' } },
          required: ['cmd'],
          type: 'object',
        },
        name: 'bash',
      },
      {
        name: 'search_docs',
        description: 'Search docs',
        input_schema: {
          type: 'object',
          properties: {
            query: { type: 'string' },
            limit: { minimum: 1, type: 'integer' },
          },
          required: ['query', 'limit'],
        },
      },
    ];

    const canonA = canonicalizeTools(anthropicA);
    const canonB = canonicalizeTools(anthropicB);

    expect(JSON.stringify(canonA)).toBe(JSON.stringify(canonB));
    expect((canonA[0] as { name: string }).name).toBe('bash');
    expect((canonA[1] as { name: string }).name).toBe('search_docs');
  });

  it('never mutates input arrays or nested objects, omits undefined, and preserves null', () => {
    const inner = Object.freeze({
      z: 1,
      a: null,
      dropMe: undefined,
      arr: Object.freeze(['z', 'a', 'm']),
    });
    const toolZ = Object.freeze({ name: 'zeta', meta: inner });
    const toolA = Object.freeze({ name: 'alpha', meta: Object.freeze({ b: true, a: false }) });
    const input = Object.freeze([toolZ, toolA]);

    const result = canonicalizeTools(input);
    expect(result).not.toBe(input);
    expect(result[0]).toEqual({ meta: { a: false, b: true }, name: 'alpha' });
    expect(result[1]).toEqual({ meta: { a: null, arr: ['z', 'a', 'm'], z: 1 }, name: 'zeta' });
    expect('dropMe' in (result[1]!.meta as Record<string, unknown>)).toBe(false);
    expect((result[1]!.meta as Record<string, unknown>).a).toBeNull();
    // Original input order and keys untouched
    expect(input[0]!.name).toBe('zeta');
    expect(Object.keys(inner)).toEqual(['z', 'a', 'dropMe', 'arr']);
  });

  it('breaks ties deterministically for duplicate names and unnamed tools, and handles empty arrays', () => {
    const empty: unknown[] = [];
    const canonEmpty = canonicalizeTools(empty);
    expect(canonEmpty).toEqual([]);
    expect(canonEmpty).not.toBe(empty);

    const dupA = [
      { name: 'dup', version: 2 },
      { name: 'dup', version: 1 },
      { type: 'file_search' },
      { type: 'code_interpreter' },
    ];
    const dupB = [
      { type: 'code_interpreter' },
      { name: 'dup', version: 1 },
      { type: 'file_search' },
      { name: 'dup', version: 2 },
    ];

    expect(JSON.stringify(canonicalizeTools(dupA))).toBe(JSON.stringify(canonicalizeTools(dupB)));
    expect(canonicalizeTools(dupA)).toEqual([
      { name: 'dup', version: 1 },
      { name: 'dup', version: 2 },
      { type: 'code_interpreter' },
      { type: 'file_search' },
    ]);
  });
});

describe('TokenTrimmer client cache-health integration', () => {
  it('surfaces provider cache fields on response.tt and metaFromHeaders', async () => {
    const headers = {
      'x-tokentrimmer-trace-id': 'trace-cache-1',
      'x-tokentrimmer-cost-usd': '0.012',
      'x-tokentrimmer-provider-cache-read-tokens': '8000',
      'x-tokentrimmer-provider-cache-write-tokens': '2000',
      'x-tokentrimmer-provider-cache-status': 'hit-and-write',
      'x-tokentrimmer-provider-cache-saved-usd': '0.0192',
    };
    const { fetchImpl } = stubFetch({ headers });
    const client = new TokenTrimmer({
      apiKey: 'tt_test_x',
      baseURL: 'http://gw.test/v1',
      fetch: fetchImpl,
    });

    const res = await client.chat.completions.create({
      model: 'claude-sonnet-4-5',
      messages: [{ role: 'user', content: 'hi' }],
    });

    expect(res.tt.providerCacheReadTokens).toBe(8000);
    expect(res.tt.providerCacheWriteTokens).toBe(2000);
    expect(res.tt.providerCacheStatus).toBe('hit-and-write');
    expect(res.tt.providerCacheSavedUsd).toBe(0.0192);

    const directMeta = metaFromHeaders(headers);
    expect(directMeta.providerCacheReadTokens).toBe(8000);
    expect(directMeta.providerCacheWriteTokens).toBe(2000);
    expect(directMeta.providerCacheStatus).toBe('hit-and-write');
    expect(directMeta.providerCacheSavedUsd).toBe(0.0192);
  });

  it('surfaces provider cache fields on stream.tt after draining', async () => {
    const sse = makeSse({
      cost_usd: 0.005,
      baseline_cost_usd: 0.02,
      saved_usd: 0.015,
      provider_cache_saved_usd: 0.0042,
      input_tokens: 10000,
      output_tokens: 50,
      cached_tokens: 8000,
      provider_cache_read_tokens: 8000,
      provider_cache_write_tokens: 1000,
      provider_cache_status: 'hit-and-write',
    });
    const { fetchImpl } = stubFetch({ sse });
    const client = new TokenTrimmer({
      apiKey: 'tt_test_x',
      baseURL: 'http://gw.test/v1',
      fetch: fetchImpl,
    });

    const stream = await client.chat.completions.create({
      model: 'claude-sonnet-4-5',
      messages: [{ role: 'user', content: 'hi' }],
      stream: true,
    });
    for await (const _chunk of stream) void _chunk;

    expect(stream.tt).not.toBeNull();
    expect(stream.tt!.providerCacheReadTokens).toBe(8000);
    expect(stream.tt!.providerCacheWriteTokens).toBe(1000);
    expect(stream.tt!.providerCacheStatus).toBe('hit-and-write');
    expect(stream.tt!.providerCacheSavedUsd).toBe(0.0042);

    const health = providerCacheHealthFromStream(stream.tt);
    expect(health.hitRatio).toBeCloseTo(8000 / 9000, 10);
    expect(health.isThrashing).toBe(false);
  });

  it('automatically triggers warnOnCacheThrash on non-streaming thrash headers', async () => {
    const warnings: CacheThrashWarning[] = [];
    const { fetchImpl } = stubFetch({
      headers: {
        'x-tokentrimmer-provider-cache-read-tokens': '500',
        'x-tokentrimmer-provider-cache-write-tokens': '9500',
        'x-tokentrimmer-provider-cache-status': 'thrash',
      },
    });
    const client = new TokenTrimmer({
      apiKey: 'tt_test_x',
      baseURL: 'http://gw.test/v1',
      fetch: fetchImpl,
      warnOnCacheThrash: {
        context: 'chat-worker',
        onWarning: (w) => warnings.push(w),
      },
    });

    await client.chat.completions.create({
      model: 'claude-sonnet-4-5',
      messages: [{ role: 'user', content: 'hi' }],
    });

    expect(warnings).toHaveLength(1);
    expect(warnings[0]!.status).toBe('thrash');
    expect(warnings[0]!.writeTokens).toBe(9500);
    expect(warnings[0]!.message).toContain('[TokenTrimmer:chat-worker]');
  });

  it('automatically triggers warnOnCacheThrash on streaming thrash usage frames', async () => {
    const warnings: CacheThrashWarning[] = [];
    const sse = makeSse({
      cost_usd: 0.03,
      baseline_cost_usd: 0.03,
      saved_usd: 0.0,
      provider_cache_saved_usd: 0.0005,
      input_tokens: 10000,
      output_tokens: 40,
      cached_tokens: 1000,
      provider_cache_read_tokens: 1000,
      provider_cache_write_tokens: 9000,
      provider_cache_status: 'thrash',
    });
    const { fetchImpl } = stubFetch({ sse });
    const client = new TokenTrimmer({
      apiKey: 'tt_test_x',
      baseURL: 'http://gw.test/v1',
      fetch: fetchImpl,
      warnOnCacheThrash: {
        onWarning: (w) => warnings.push(w),
      },
    });

    const stream = await client.chat.completions.create({
      model: 'claude-sonnet-4-5',
      messages: [{ role: 'user', content: 'hi' }],
      stream: true,
    });
    expect(warnings).toHaveLength(0);
    for await (const _chunk of stream) void _chunk;

    expect(warnings).toHaveLength(1);
    expect(warnings[0]!.status).toBe('thrash');
    expect(warnings[0]!.readTokens).toBe(1000);
    expect(warnings[0]!.writeTokens).toBe(9000);
  });

  it('supports boolean warnOnCacheThrash: true using console.warn', async () => {
    const spy = vi.spyOn(console, 'warn').mockImplementation(() => {});
    try {
      const { fetchImpl } = stubFetch({
        headers: {
          'x-tokentrimmer-provider-cache-read-tokens': '200',
          'x-tokentrimmer-provider-cache-write-tokens': '5000',
          'x-tokentrimmer-provider-cache-status': 'thrash',
        },
      });
      const client = new TokenTrimmer({
        apiKey: 'tt_test_x',
        baseURL: 'http://gw.test/v1',
        fetch: fetchImpl,
        warnOnCacheThrash: true,
      });
      await client.chat.completions.create({
        model: 'claude-sonnet-4-5',
        messages: [{ role: 'user', content: 'hi' }],
      });
      expect(spy).toHaveBeenCalledTimes(1);
    } finally {
      spy.mockRestore();
    }
  });

  it('automatically canonicalizes tools in request body when canonicalizeTools: true without mutating caller input', async () => {
    const { calls, fetchImpl } = stubFetch();
    const client = new TokenTrimmer({
      apiKey: 'tt_test_x',
      baseURL: 'http://gw.test/v1',
      fetch: fetchImpl,
      canonicalizeTools: true,
    });

    const callerTools: ChatCompletionTool[] = [
      {
        type: 'function',
        function: {
          parameters: {
            required: ['b', 'a'],
            properties: {
              b: { type: 'string' },
              a: { type: 'number' },
            },
            type: 'object',
          },
          name: 'zebra_tool',
          description: 'Last alphabetically',
        },
      },
      {
        type: 'function',
        function: {
          name: 'alpha_tool',
          description: 'First alphabetically',
          parameters: {
            properties: { z: { type: 'boolean' }, a: { type: 'string' } },
            type: 'object',
          },
        },
      },
    ];
    const snapshot = JSON.stringify(callerTools);

    await client.chat.completions.create({
      model: 'claude-sonnet-4-5',
      messages: [{ role: 'user', content: 'hi' }],
      tools: callerTools,
    });

    // Caller's tools array and nested key ordering must remain completely unmutated.
    expect(JSON.stringify(callerTools)).toBe(snapshot);

    const sentBody = JSON.parse(calls[0]!.init.body as string) as {
      tools: Array<{ function: { name: string; parameters: Record<string, unknown> } }>;
    };
    expect(sentBody.tools.map((t) => t.function.name)).toEqual(['alpha_tool', 'zebra_tool']);
    expect(Object.keys(sentBody.tools[1]!.function.parameters)).toEqual([
      'properties',
      'required',
      'type',
    ]);
    expect(
      Object.keys(sentBody.tools[1]!.function.parameters.properties as Record<string, unknown>),
    ).toEqual(['a', 'b']);
    // Array order inside `required` is preserved.
    expect(sentBody.tools[1]!.function.parameters.required).toEqual(['b', 'a']);
  });
});

function deepFreeze<T>(obj: T): T {
  if (obj !== null && typeof obj === 'object') {
    Object.freeze(obj);
    for (const value of Object.values(obj as Record<string, unknown>)) {
      deepFreeze(value);
    }
  }
  return obj;
}

describe('standalone subpath exports', () => {
  it('re-exports identical references from index and cache-health subpath', () => {
    expect(prepareAnthropicCache).toBe(standalonePrepareAnthropicCache);
    expect(prepareOpenAICache).toBe(standalonePrepareOpenAICache);
    expect(extractProviderCacheHealthFromUsage).toBe(standaloneExtractFromUsage);
    expect(wrapAnthropic).toBe(standaloneWrapAnthropic);
    expect(wrapOpenAI).toBe(standaloneWrapOpenAI);
    expect(wrapGemini).toBe(standaloneWrapGemini);
  });
});

describe('prepareAnthropicCache', () => {
  it('canonicalizes tools, lifts string system, places 5m/1h breakpoints, and never mutates deep-frozen input', () => {
    const input = deepFreeze({
      model: 'claude-sonnet-4-6',
      max_tokens: 1024,
      system: 'You are a deterministic assistant.',
      tools: [
        {
          name: 'write_file',
          description: 'Write',
          input_schema: {
            required: ['b', 'a'],
            properties: { b: { type: 'string' }, a: { type: 'number' } },
            type: 'object',
          },
        },
        {
          name: 'read_file',
          description: 'Read',
          input_schema: { properties: { path: { type: 'string' } }, type: 'object' },
        },
      ],
      messages: [{ role: 'user', content: 'hi' }],
    });

    const out5m = prepareAnthropicCache(input);
    expect(out5m).not.toBe(input);
    expect(out5m.tools.map((t) => t.name)).toEqual(['read_file', 'write_file']);
    expect((out5m.tools[0] as Record<string, unknown>).cache_control).toBeUndefined();
    expect((out5m.tools[1] as Record<string, unknown>).cache_control).toEqual({
      type: 'ephemeral',
    });
    expect(Object.keys(out5m.tools[1]!.input_schema)).toEqual(['properties', 'required', 'type']);
    expect(out5m.tools[1]!.input_schema.required).toEqual(['b', 'a']);
    expect(out5m.system).toEqual([
      {
        type: 'text',
        text: 'You are a deterministic assistant.',
        cache_control: { type: 'ephemeral' },
      },
    ]);

    const out1h = prepareAnthropicCache(input, { ttl: '1h' });
    expect((out1h.tools[1] as Record<string, unknown>).cache_control).toEqual({
      type: 'ephemeral',
      ttl: '1h',
    });
    expect(out1h.system).toEqual([
      {
        type: 'text',
        text: 'You are a deterministic assistant.',
        cache_control: { type: 'ephemeral', ttl: '1h' },
      },
    ]);
  });

  it('preserves trailing cache_control on tools[last] across canonicalization', () => {
    const input = deepFreeze({
      model: 'claude-sonnet-4-6',
      max_tokens: 512,
      tools: [
        { name: 'write_file', input_schema: { type: 'object' } },
        {
          name: 'read_file',
          input_schema: { type: 'object' },
          cache_control: { type: 'ephemeral', ttl: '1h' },
        },
      ],
      messages: [{ role: 'user', content: 'hi' }],
    });

    const out = prepareAnthropicCache(input);
    expect(out.tools.map((t) => t.name)).toEqual(['read_file', 'write_file']);
    expect((out.tools[0] as Record<string, unknown>).cache_control).toBeUndefined();
    expect((out.tools[1] as Record<string, unknown>).cache_control).toEqual({
      type: 'ephemeral',
      ttl: '1h',
    });
  });

  it('places cache_control on system[last] block array without overwriting existing system cache_control or lifting empty string', () => {
    const arrInput = deepFreeze({
      model: 'claude-sonnet-4-6',
      system: [
        { type: 'text', text: 'Part 1' },
        { type: 'text', text: 'Part 2' },
      ],
      messages: [{ role: 'user', content: 'hi' }],
    });
    const outArr = prepareAnthropicCache(arrInput);
    expect((outArr.system[0] as Record<string, unknown>).cache_control).toBeUndefined();
    expect((outArr.system[1] as Record<string, unknown>).cache_control).toEqual({
      type: 'ephemeral',
    });

    const existingSys = deepFreeze({
      model: 'claude-sonnet-4-6',
      system: [
        { type: 'text', text: 'Part 1', cache_control: { type: 'ephemeral', ttl: '1h' } },
        { type: 'text', text: 'Part 2' },
      ],
      messages: [{ role: 'user', content: 'hi' }],
    });
    const outExisting = prepareAnthropicCache(existingSys);
    expect((outExisting.system[0] as Record<string, unknown>).cache_control).toEqual({
      type: 'ephemeral',
      ttl: '1h',
    });
    expect((outExisting.system[1] as Record<string, unknown>).cache_control).toBeUndefined();

    const emptySys = prepareAnthropicCache({ model: 'claude-sonnet-4-6', system: '', messages: [] });
    expect(emptySys.system).toBe('');
  });

  it('enforces Anthropic <= 4 breakpoint cap keeping first 2 and last 2 in tools -> system -> messages order', () => {
    const input = deepFreeze({
      model: 'claude-sonnet-4-6',
      tools: [{ name: 't1', input_schema: { type: 'object' } }],
      system: 'Static instructions',
      messages: [
        {
          role: 'user',
          content: [{ type: 'text', text: 'm0', cache_control: { type: 'ephemeral' } }],
        },
        {
          role: 'assistant',
          content: [{ type: 'text', text: 'm1', cache_control: { type: 'ephemeral' } }],
        },
        {
          role: 'user',
          content: [{ type: 'text', text: 'm2', cache_control: { type: 'ephemeral' } }],
        },
        {
          role: 'assistant',
          content: [{ type: 'text', text: 'm3', cache_control: { type: 'ephemeral' } }],
        },
      ],
    });

    // Total breakpoints before cap = 6: [tools[0], system[0], m0, m1, m2, m3]
    // Kept = first 2 (tools[0], system[0]) and last 2 (m2, m3). m0 and m1 stripped.
    const out = prepareAnthropicCache(input);
    expect((out.tools[0] as Record<string, unknown>).cache_control).toEqual({ type: 'ephemeral' });
    expect(((out.system as unknown as Array<Record<string, unknown>>)[0]!).cache_control).toEqual({
      type: 'ephemeral',
    });
    expect((out.messages[0]!.content[0] as Record<string, unknown>).cache_control).toBeUndefined();
    expect((out.messages[1]!.content[0] as Record<string, unknown>).cache_control).toBeUndefined();
    expect((out.messages[2]!.content[0] as Record<string, unknown>).cache_control).toEqual({
      type: 'ephemeral',
    });
    expect((out.messages[3]!.content[0] as Record<string, unknown>).cache_control).toEqual({
      type: 'ephemeral',
    });
  });

  it('enforces monotonic 1h -> 5m TTL ordering by promoting earlier 5m/default breakpoints', () => {
    const input = deepFreeze({
      model: 'claude-sonnet-4-6',
      tools: [{ name: 't1', input_schema: { type: 'object' }, cache_control: { type: 'ephemeral' } }],
      system: [{ type: 'text', text: 'sys', cache_control: { type: 'ephemeral', ttl: '5m' } }],
      messages: [
        {
          role: 'user',
          content: [{ type: 'text', text: 'u1', cache_control: { type: 'ephemeral', ttl: '1h' } }],
        },
        {
          role: 'assistant',
          content: [{ type: 'text', text: 'a1', cache_control: { type: 'ephemeral' } }],
        },
      ],
    });

    const out = prepareAnthropicCache(input);
    expect((out.tools[0] as Record<string, unknown>).cache_control).toEqual({
      type: 'ephemeral',
      ttl: '1h',
    });
    expect((out.system[0] as Record<string, unknown>).cache_control).toEqual({
      type: 'ephemeral',
      ttl: '1h',
    });
    expect((out.messages[0]!.content[0] as Record<string, unknown>).cache_control).toEqual({
      type: 'ephemeral',
      ttl: '1h',
    });
    // Trailing 5m/default breakpoint AFTER 1h remains valid and untouched.
    expect((out.messages[1]!.content[0] as Record<string, unknown>).cache_control).toEqual({
      type: 'ephemeral',
    });
  });

  it('invokes onVolatileWarning for ISO dates, UUIDs, current_time, request_id, and session_id', () => {
    const received: string[][] = [];
    prepareAnthropicCache(
      {
        model: 'claude-sonnet-4-6',
        system:
          'Today is 2026-12-18T10:00:00Z. trace=550e8400-e29b-41d4-a716-446655440000 ' +
          'current_time request_id session_id',
        messages: [],
      },
      { onVolatileWarning: (markers) => received.push(markers) },
    );
    expect(received).toEqual([['iso_date', 'uuid', 'current_time', 'request_id', 'session_id']]);

    const cleanReceived: string[][] = [];
    prepareAnthropicCache(
      {
        model: 'claude-sonnet-4-6',
        system: [{ type: 'text', text: 'You are a static deterministic assistant.' }],
        messages: [],
      },
      { onVolatileWarning: (markers) => cleanReceived.push(markers) },
    );
    expect(cleanReceived).toEqual([]);
  });

  it('respects canonicalizeTools: false', () => {
    const input = deepFreeze({
      model: 'claude-sonnet-4-6',
      tools: [
        { name: 'zeta', input_schema: { type: 'object' } },
        { name: 'alpha', input_schema: { type: 'object' } },
      ],
      messages: [],
    });
    const out = prepareAnthropicCache(input, { canonicalizeTools: false });
    expect(out.tools.map((t) => t.name)).toEqual(['zeta', 'alpha']);
    expect((out.tools[1] as Record<string, unknown>).cache_control).toEqual({ type: 'ephemeral' });
  });
});

describe('prepareOpenAICache', () => {
  it('derives deterministic prompt_cache_key matching Python SHA-256 parity and canonicalizes tools without mutation', () => {
    const turn1 = deepFreeze({
      model: 'gpt-4o',
      messages: [
        { role: 'system', content: 'You are a helpful coding assistant.' },
        { role: 'user', content: 'Turn 1' },
      ],
      tools: [
        { type: 'function', function: { name: 'zebra', parameters: { b: 2, a: 1 } } },
        { type: 'function', function: { name: 'alpha', parameters: { type: 'object' } } },
      ],
    });
    const turn2 = deepFreeze({
      model: 'gpt-4o',
      messages: [
        { role: 'system', content: 'You are a helpful coding assistant.' },
        { role: 'user', content: 'Turn 1' },
        { role: 'assistant', content: 'Sure!' },
        { role: 'user', content: 'Turn 2 with completely different user content' },
      ],
      // Reordered tools + reordered schema keys should hash identically.
      tools: [
        { type: 'function', function: { name: 'alpha', parameters: { type: 'object' } } },
        { type: 'function', function: { name: 'zebra', parameters: { a: 1, b: 2 } } },
      ],
    });

    const out1 = prepareOpenAICache(turn1, { namespace: 'Code Review', retention: '24h' });
    const out2 = prepareOpenAICache(turn2, { namespace: 'Code Review', retention: '24h' });

    // Cross-language SHA-256 parity vector matching sdk-python `prepare_openai_cache`.
    expect((out1 as Record<string, unknown>).prompt_cache_key).toBe('tt-cache-code-review-d1e939dd5879');
    expect((out2 as Record<string, unknown>).prompt_cache_key).toBe('tt-cache-code-review-d1e939dd5879');
    expect((out1 as Record<string, unknown>).prompt_cache_retention).toBe('24h');
    expect(out1.tools.map((t) => t.function.name)).toEqual(['alpha', 'zebra']);

    // Verify pure-TS SHA-256 matches Node crypto directly.
    const expectedPayload = JSON.stringify({
      instructions: '',
      model: 'gpt-4o',
      namespace: 'Code Review',
      system: [{ content: 'You are a helpful coding assistant.', role: 'system' }],
      tools: canonicalizeTools(turn1.tools),
    });
    const nodeDigest12 = createHash('sha256').update(expectedPayload, 'utf8').digest('hex').slice(0, 12);
    expect((out1 as Record<string, unknown>).prompt_cache_key).toBe(`tt-cache-code-review-${nodeDigest12}`);
  });

  it('preserves caller-supplied prompt_cache_key and prompt_cache_retention, but replaces blank key', () => {
    const explicit = prepareOpenAICache(
      {
        model: 'gpt-4o',
        messages: [{ role: 'user', content: 'hi' }],
        prompt_cache_key: 'caller-custom-key',
        prompt_cache_retention: 'in_memory',
      },
      { namespace: 'ignored', retention: '24h' },
    );
    expect(explicit.prompt_cache_key).toBe('caller-custom-key');
    expect(explicit.prompt_cache_retention).toBe('in_memory');

    const blank = prepareOpenAICache({
      model: 'gpt-5.4',
      instructions: 'Be concise.',
      input: [{ role: 'user', content: 'hi' }],
      prompt_cache_key: '   ',
    });
    expect(blank.prompt_cache_key).toMatch(/^tt-cache-gpt-5-4-[0-9a-f]{12}$/);
  });

  it('produces different prompt_cache_key when system prompt or namespace changes', () => {
    const a = prepareOpenAICache({
      model: 'gpt-4o',
      messages: [{ role: 'developer', content: 'Prompt A' }],
    });
    const b = prepareOpenAICache({
      model: 'gpt-4o',
      messages: [{ role: 'developer', content: 'Prompt B' }],
    });
    const c = prepareOpenAICache(
      { model: 'gpt-4o', messages: [{ role: 'developer', content: 'Prompt A' }] },
      { namespace: 'other-ns' },
    );
    expect((a as Record<string, unknown>).prompt_cache_key).not.toBe(
      (b as Record<string, unknown>).prompt_cache_key,
    );
    expect((a as Record<string, unknown>).prompt_cache_key).not.toBe(
      (c as Record<string, unknown>).prompt_cache_key,
    );
  });

  it('auto-enables stream_options.include_usage for streaming Chat Completions without mutating input or affecting Responses', () => {
    const chatStream = deepFreeze({
      model: 'gpt-4o',
      messages: [{ role: 'user', content: 'hi' }],
      stream: true,
    });
    const outChat = prepareOpenAICache(chatStream) as Record<string, unknown>;
    expect(outChat.stream_options).toEqual({ include_usage: true });

    const withOtherOpt = deepFreeze({
      model: 'gpt-4o',
      messages: [{ role: 'user', content: 'hi' }],
      stream: true,
      stream_options: { extra_flag: true },
    });
    const outMerged = prepareOpenAICache(withOtherOpt) as Record<string, unknown>;
    expect(outMerged.stream_options).toEqual({ extra_flag: true, include_usage: true });

    const optedOut = deepFreeze({
      model: 'gpt-4o',
      messages: [{ role: 'user', content: 'hi' }],
      stream: true,
      stream_options: { include_usage: false },
    });
    const outOptedOut = prepareOpenAICache(optedOut) as Record<string, unknown>;
    expect(outOptedOut.stream_options).toEqual({ include_usage: false });

    const nonStream = prepareOpenAICache({
      model: 'gpt-4o',
      messages: [{ role: 'user', content: 'hi' }],
      stream: false,
    }) as Record<string, unknown>;
    expect(nonStream.stream_options).toBeUndefined();

    const responsesStream = prepareOpenAICache({
      model: 'gpt-5.4',
      input: 'hi',
      stream: true,
    }) as Record<string, unknown>;
    expect(responsesStream.stream_options).toBeUndefined();
  });
});

describe('extractProviderCacheHealthFromUsage', () => {
  it('parses native Anthropic usage including thrash, hit-and-write, write, hit, and cache_creation breakdown', () => {
    const thrash = extractProviderCacheHealthFromUsage({
      input_tokens: 150,
      cache_read_input_tokens: 1000,
      cache_creation_input_tokens: 9000,
      output_tokens: 40,
    });
    expect(thrash).toEqual({
      readTokens: 1000,
      writeTokens: 9000,
      status: 'thrash',
      savedUsd: null,
      hitRatio: 0.1,
      isThrashing: true,
    });

    const warnings: CacheThrashWarning[] = [];
    const emitted = warnOnCacheThrash(thrash, { onWarning: (w) => warnings.push(w) });
    expect(emitted).not.toBeNull();
    expect(warnings).toHaveLength(1);

    const breakdown = extractProviderCacheHealthFromUsage({
      input_tokens: 100,
      cache_read_input_tokens: 8000,
      cache_creation: {
        ephemeral_5m_input_tokens: 1000,
        ephemeral_1h_input_tokens: 1000,
      },
    });
    expect(breakdown).toEqual({
      readTokens: 8000,
      writeTokens: 2000,
      status: 'hit-and-write',
      savedUsd: null,
      hitRatio: 0.8,
      isThrashing: false,
    });
  });

  it('parses native OpenAI Chat Completions and Responses API usage', () => {
    const chat = extractProviderCacheHealthFromUsage({
      prompt_tokens: 10000,
      completion_tokens: 120,
      prompt_tokens_details: { cached_tokens: 7500 },
    });
    expect(chat).toEqual({
      readTokens: 7500,
      writeTokens: 0,
      status: 'hit',
      savedUsd: null,
      hitRatio: 0.75,
      isThrashing: false,
    });

    const responses = extractProviderCacheHealthFromUsage({
      input_tokens: 8000,
      output_tokens: 200,
      input_tokens_details: { cached_tokens: 6000 },
    });
    expect(responses).toEqual({
      readTokens: 6000,
      writeTokens: 0,
      status: 'hit',
      savedUsd: null,
      hitRatio: 0.75,
      isThrashing: false,
    });

    const zeroCached = extractProviderCacheHealthFromUsage({
      input_tokens: 8000,
      input_tokens_details: { cached_tokens: 0 },
    });
    expect(zeroCached).toEqual({
      readTokens: 0,
      writeTokens: 0,
      status: null,
      savedUsd: null,
      hitRatio: 0,
      isThrashing: false,
    });
  });

  it('handles missing, null, or non-cache usage cleanly', () => {
    const empty: ProviderCacheHealth = {
      readTokens: null,
      writeTokens: null,
      status: null,
      savedUsd: null,
      hitRatio: null,
      isThrashing: false,
    };
    expect(extractProviderCacheHealthFromUsage(null)).toEqual(empty);
    expect(extractProviderCacheHealthFromUsage(undefined)).toEqual(empty);
    expect(extractProviderCacheHealthFromUsage({ input_tokens: 500, output_tokens: 50 })).toEqual(
      empty,
    );
  });

  it('parses Google Gemini usageMetadata in both camelCase and snake_case', () => {
    const camel = extractProviderCacheHealthFromUsage({
      promptTokenCount: 10000,
      cachedContentTokenCount: 8000,
      candidatesTokenCount: 150,
    });
    expect(camel).toEqual({
      readTokens: 8000,
      writeTokens: 0,
      status: 'hit',
      savedUsd: null,
      hitRatio: 0.8,
      isThrashing: false,
    });

    const snake = extractProviderCacheHealthFromUsage({
      prompt_token_count: 10000,
      cached_content_token_count: 6000,
      candidates_token_count: 100,
    });
    expect(snake).toEqual({
      readTokens: 6000,
      writeTokens: 0,
      status: 'hit',
      savedUsd: null,
      hitRatio: 0.6,
      isThrashing: false,
    });

    const wrappedCamel = extractProviderCacheHealthFromUsage({
      usageMetadata: { promptTokenCount: 4000, cachedContentTokenCount: 1000 },
    });
    expect(wrappedCamel.readTokens).toBe(1000);
    expect(wrappedCamel.hitRatio).toBeCloseTo(0.25, 10);

    const wrappedSnake = extractProviderCacheHealthFromUsage({
      usage_metadata: { prompt_token_count: 4000, cached_content_token_count: 0 },
    });
    expect(wrappedSnake).toEqual({
      readTokens: 0,
      writeTokens: 0,
      status: null,
      savedUsd: null,
      hitRatio: 0,
      isThrashing: false,
    });

    const unmeasured = extractProviderCacheHealthFromUsage({
      promptTokenCount: 5000,
      candidatesTokenCount: 80,
    });
    expect(unmeasured.readTokens).toBeNull();
    expect(unmeasured.status).toBeNull();
  });
});

describe('wrapAnthropic', () => {
  it('prepares outbound params, inspects native usage, warns on thrash, no-ops on streams, and preserves other client members', async () => {
    const seenParams: Array<Record<string, unknown>> = [];
    const seenOpts: unknown[] = [];
    const fakeAnthropic = {
      apiKey: 'sk-ant-fake',
      models: {
        list: async () => ['claude-sonnet-4-6'],
      },
      messages: {
        countTokens: async () => ({ input_tokens: 42 }),
        create: async (params: Record<string, unknown>, reqOpts?: unknown) => {
          seenParams.push(params);
          seenOpts.push(reqOpts);
          if (params.stream) {
            return {
              async *[Symbol.asyncIterator]() {
                yield { type: 'message_start' };
              },
            };
          }
          return {
            id: 'msg_1',
            usage: {
              input_tokens: 100,
              cache_read_input_tokens: 500,
              cache_creation_input_tokens: 8000,
              output_tokens: 20,
            },
          };
        },
      },
    };

    const healthEvents: ProviderCacheHealth[] = [];
    const warnings: CacheThrashWarning[] = [];
    const volatileWarnings: string[][] = [];

    const wrapped = wrapAnthropic(fakeAnthropic, {
      ttl: '1h',
      onVolatileWarning: (m) => volatileWarnings.push(m),
      onCacheHealth: (h) => healthEvents.push(h),
      warnOnCacheThrash: { context: 'direct-claude', onWarning: (w) => warnings.push(w) },
    });

    const callerInput = deepFreeze({
      model: 'claude-sonnet-4-6',
      max_tokens: 256,
      system: 'Date: 2026-12-18',
      tools: [
        { name: 'z_tool', input_schema: { type: 'object' } },
        { name: 'a_tool', input_schema: { type: 'object' } },
      ],
      messages: [{ role: 'user', content: 'hi' }],
    });

    const res = await wrapped.messages.create(callerInput, { timeout: 5000 });
    expect((res as { id: string }).id).toBe('msg_1');
    expect(seenOpts[0]).toEqual({ timeout: 5000 });
    expect((seenParams[0]!.tools as Array<{ name: string }>).map((t) => t.name)).toEqual([
      'a_tool',
      'z_tool',
    ]);
    expect((seenParams[0]!.tools as Array<Record<string, unknown>>)[1]!.cache_control).toEqual({
      type: 'ephemeral',
      ttl: '1h',
    });
    expect(volatileWarnings).toEqual([['iso_date']]);
    expect(healthEvents).toHaveLength(1);
    expect(healthEvents[0]!.status).toBe('thrash');
    expect(warnings).toHaveLength(1);
    expect(warnings[0]!.message).toContain('[TokenTrimmer:direct-claude]');

    // Streaming response lacking .usage safely no-ops without consuming stream.
    const stream = await wrapped.messages.create({
      model: 'claude-sonnet-4-6',
      max_tokens: 64,
      messages: [{ role: 'user', content: 'hi' }],
      stream: true,
    });
    expect(healthEvents).toHaveLength(1);
    expect(warnings).toHaveLength(1);
    const chunks: unknown[] = [];
    for await (const c of stream as AsyncIterable<unknown>) chunks.push(c);
    expect(chunks).toEqual([{ type: 'message_start' }]);

    // Unrelated properties and methods are transparently preserved.
    expect(wrapped.apiKey).toBe('sk-ant-fake');
    expect(await wrapped.models.list()).toEqual(['claude-sonnet-4-6']);
    expect(await wrapped.messages.countTokens()).toEqual({ input_tokens: 42 });
    expect(wrapped.messages).toBe(wrapped.messages);
  });
});

describe('wrapOpenAI', () => {
  it('intercepts both chat.completions.create and responses.create, preserves withResponse and other members', async () => {
    const seenChat: Array<Record<string, unknown>> = [];
    const seenResponses: Array<Record<string, unknown>> = [];

    const fakeOpenAI = {
      baseURL: 'https://api.openai.com/v1',
      embeddings: {
        create: async () => ({ data: [{ embedding: [0.1] }] }),
      },
      chat: {
        completions: {
          create: (params: Record<string, unknown>) => {
            seenChat.push(params);
            const data = {
              id: 'chatcmpl-1',
              usage: {
                prompt_tokens: 10000,
                completion_tokens: 50,
                prompt_tokens_details: { cached_tokens: 8000 },
              },
            };
            const p = Promise.resolve(data);
            return Object.assign(p, {
              withResponse: async () => ({ data, response: new Response('{}') }),
              asResponse: async () => new Response('{}'),
            });
          },
        },
      },
      responses: {
        create: async (params: Record<string, unknown>) => {
          seenResponses.push(params);
          if (params.stream) {
            return {
              async *[Symbol.asyncIterator]() {
                yield { type: 'response.output_text.delta' };
              },
            };
          }
          return {
            id: 'resp_1',
            usage: {
              input_tokens: 8000,
              output_tokens: 100,
              input_tokens_details: { cached_tokens: 6000 },
            },
          };
        },
      },
    };

    const healthEvents: ProviderCacheHealth[] = [];
    const wrapped = wrapOpenAI(fakeOpenAI, {
      namespace: 'agent-prod',
      retention: '24h',
      onCacheHealth: (h) => healthEvents.push(h),
    });

    // 1. chat.completions.create via withResponse()
    const { data: chatData } = await wrapped.chat.completions
      .create(
        deepFreeze({
          model: 'gpt-4o',
          messages: [
            { role: 'system', content: 'Static system' },
            { role: 'user', content: 'hi' },
          ],
          tools: [
            { type: 'function', function: { name: 'b_tool', parameters: { type: 'object' } } },
            { type: 'function', function: { name: 'a_tool', parameters: { type: 'object' } } },
          ],
        }),
      )
      .withResponse();
    expect(chatData.id).toBe('chatcmpl-1');
    expect(seenChat[0]!.prompt_cache_key).toMatch(/^tt-cache-agent-prod-[0-9a-f]{12}$/);
    expect(seenChat[0]!.prompt_cache_retention).toBe('24h');
    expect(
      (seenChat[0]!.tools as Array<{ function: { name: string } }>).map((t) => t.function.name),
    ).toEqual(['a_tool', 'b_tool']);
    expect(healthEvents).toHaveLength(1);
    expect(healthEvents[0]!.readTokens).toBe(8000);
    expect(healthEvents[0]!.hitRatio).toBeCloseTo(0.8, 10);

    // 2. responses.create
    const respData = await wrapped.responses.create({
      model: 'gpt-5.4',
      instructions: 'Static instructions',
      input: 'hello',
    });
    expect((respData as { id: string }).id).toBe('resp_1');
    expect(seenResponses[0]!.prompt_cache_key).toMatch(/^tt-cache-agent-prod-[0-9a-f]{12}$/);
    expect(seenResponses[0]!.prompt_cache_retention).toBe('24h');
    expect(healthEvents).toHaveLength(2);
    expect(healthEvents[1]!.readTokens).toBe(6000);
    expect(healthEvents[1]!.hitRatio).toBeCloseTo(0.75, 10);

    // 3. streaming responses.create safely no-ops
    const stream = await wrapped.responses.create({
      model: 'gpt-5.4',
      input: 'hello',
      stream: true,
    });
    expect(healthEvents).toHaveLength(2);
    const items: unknown[] = [];
    for await (const item of stream as AsyncIterable<unknown>) items.push(item);
    expect(items).toEqual([{ type: 'response.output_text.delta' }]);

    // 4. transparent passthrough of unrelated properties/methods
    expect(wrapped.baseURL).toBe('https://api.openai.com/v1');
    expect(await wrapped.embeddings.create()).toEqual({ data: [{ embedding: [0.1] }] });
    expect(wrapped.chat).toBe(wrapped.chat);
    expect(wrapped.chat.completions).toBe(wrapped.chat.completions);
    expect(wrapped.responses).toBe(wrapped.responses);
  });

  it('passively inspects streaming chat.completions and responses without mutating chunks and sets stream_options.include_usage', async () => {
    const seenChat: Array<Record<string, unknown>> = [];
    const seenResponses: Array<Record<string, unknown>> = [];

    const chatChunk1 = {
      id: 'chatcmpl-s1',
      object: 'chat.completion.chunk',
      choices: [{ index: 0, delta: { content: 'Hello' }, finish_reason: null }],
    };
    const chatChunk2 = {
      id: 'chatcmpl-s1',
      object: 'chat.completion.chunk',
      choices: [],
      usage: {
        prompt_tokens: 10000,
        completion_tokens: 40,
        prompt_tokens_details: { cached_tokens: 7500 },
      },
    };
    const respEv1 = { type: 'response.created', response: { id: 'resp_s1', status: 'in_progress' } };
    const respEv2 = { type: 'response.output_text.delta', delta: 'Hi' };
    const respEv3 = {
      type: 'response.completed',
      response: {
        id: 'resp_s1',
        status: 'completed',
        usage: {
          input_tokens: 8000,
          output_tokens: 30,
          input_tokens_details: { cached_tokens: 6000 },
        },
      },
    };

    const fakeOpenAI = {
      chat: {
        completions: {
          create: (params: Record<string, unknown>) => {
            seenChat.push(params);
            const stream = {
              controller: { abort: vi.fn() },
              async *[Symbol.asyncIterator]() {
                yield chatChunk1;
                yield chatChunk2;
              },
            };
            const p = Promise.resolve(stream);
            return Object.assign(p, {
              withResponse: async () => ({ data: stream, response: new Response('') }),
              asResponse: async () => new Response(''),
            });
          },
        },
      },
      responses: {
        create: async (params: Record<string, unknown>) => {
          seenResponses.push(params);
          return {
            async *[Symbol.asyncIterator]() {
              yield respEv1;
              yield respEv2;
              yield respEv3;
            },
          };
        },
      },
    };

    const healthEvents: ProviderCacheHealth[] = [];
    const wrapped = wrapOpenAI(fakeOpenAI, {
      namespace: 'stream-test',
      onCacheHealth: (h) => healthEvents.push(h),
    });

    // 1. Chat completions stream sets stream_options.include_usage = true automatically.
    const chatStream = await wrapped.chat.completions.create(
      deepFreeze({
        model: 'gpt-4o',
        messages: [{ role: 'user', content: 'hi' }],
        stream: true,
      }),
    );
    expect(seenChat[0]!.stream_options).toEqual({ include_usage: true });
    // Must not eagerly consume before iteration.
    expect(healthEvents).toHaveLength(0);

    const receivedChat: unknown[] = [];
    for await (const c of chatStream as AsyncIterable<unknown>) receivedChat.push(c);
    expect(receivedChat).toHaveLength(2);
    expect(receivedChat[0]).toBe(chatChunk1);
    expect(receivedChat[1]).toBe(chatChunk2);
    expect(healthEvents).toHaveLength(1);
    expect(healthEvents[0]!.readTokens).toBe(7500);
    expect(healthEvents[0]!.hitRatio).toBeCloseTo(0.75, 10);

    // 2. Explicit stream_options.include_usage: false is preserved; withResponse() also wraps stream.
    const { data: chatStream2 } = await wrapped.chat.completions
      .create({
        model: 'gpt-4o',
        messages: [{ role: 'user', content: 'hi' }],
        stream: true,
        stream_options: { include_usage: false },
      })
      .withResponse();
    expect(seenChat[1]!.stream_options).toEqual({ include_usage: false });
    for await (const _ of chatStream2 as AsyncIterable<unknown>) {
      // drain
    }
    expect(healthEvents).toHaveLength(2);

    // 3. Responses API stream inspects response.completed without injecting stream_options.
    const respStream = await wrapped.responses.create({
      model: 'gpt-5.4',
      input: 'hello',
      stream: true,
    });
    expect(seenResponses[0]!.stream_options).toBeUndefined();
    const receivedResp: unknown[] = [];
    for await (const ev of respStream as AsyncIterable<unknown>) receivedResp.push(ev);
    expect(receivedResp).toEqual([respEv1, respEv2, respEv3]);
    expect(receivedResp[2]).toBe(respEv3);
    expect(healthEvents).toHaveLength(3);
    expect(healthEvents[2]!.readTokens).toBe(6000);
    expect(healthEvents[2]!.hitRatio).toBeCloseTo(0.75, 10);
  });
});

describe('wrapAnthropic streaming', () => {
  it('observes messages.create({ stream: true }) and messages.stream(...) via events and finalMessage() without double-emitting', async () => {
    const seenStreamParams: Array<Record<string, unknown>> = [];

    const startEv = {
      type: 'message_start',
      message: {
        id: 'msg_s1',
        usage: {
          input_tokens: 120,
          cache_read_input_tokens: 400,
          cache_creation_input_tokens: 9000,
          output_tokens: 1,
        },
      },
    };
    const deltaEv = {
      type: 'message_delta',
      delta: { stop_reason: 'end_turn' },
      usage: { output_tokens: 45, cache_read_input_tokens: null },
    };
    const stopEv = { type: 'message_stop' };

    const gwStartEv = {
      type: 'message_start',
      message: { id: 'msg_gw', usage: { input_tokens: 0, output_tokens: 0 } },
    };
    const gwDeltaEv = {
      type: 'message_delta',
      delta: { stop_reason: 'end_turn' },
      usage: {
        input_tokens: 100,
        output_tokens: 25,
        cache_read_input_tokens: 8000,
        cache_creation_input_tokens: 0,
      },
    };

    const abortSpy = vi.fn();
    const makeFakeMessageStream = () => {
      const finalMsg = {
        id: 'msg_helper',
        usage: {
          input_tokens: 50,
          cache_read_input_tokens: 300,
          cache_creation_input_tokens: 7000,
          output_tokens: 30,
        },
      };
      return {
        abort: abortSpy,
        async *[Symbol.asyncIterator]() {
          yield startEv;
          yield deltaEv;
          yield stopEv;
        },
        async finalMessage() {
          return finalMsg;
        },
      };
    };

    let createCall = 0;
    const fakeAnthropic = {
      messages: {
        create: async (_params: Record<string, unknown>) => {
          createCall += 1;
          const events = createCall === 1 ? [startEv, deltaEv, stopEv] : [gwStartEv, gwDeltaEv, stopEv];
          return {
            async *[Symbol.asyncIterator]() {
              for (const e of events) yield e;
            },
          };
        },
        stream: (params: Record<string, unknown>) => {
          seenStreamParams.push(params);
          return makeFakeMessageStream();
        },
      },
    };

    const healthEvents: ProviderCacheHealth[] = [];
    const warnings: CacheThrashWarning[] = [];
    const wrapped = wrapAnthropic(fakeAnthropic, {
      onCacheHealth: (h) => healthEvents.push(h),
      warnOnCacheThrash: { context: 'anth-stream', onWarning: (w) => warnings.push(w) },
    });

    // 1. messages.create({ stream: true }) native Anthropic usage (thrash in message_start, null in message_delta).
    const s1 = await wrapped.messages.create({
      model: 'claude-sonnet-4-6',
      max_tokens: 128,
      messages: [{ role: 'user', content: 'hi' }],
      stream: true,
    });
    const out1: unknown[] = [];
    for await (const ev of s1 as AsyncIterable<unknown>) out1.push(ev);
    expect(out1).toEqual([startEv, deltaEv, stopEv]);
    expect(out1[0]).toBe(startEv);
    expect(healthEvents).toHaveLength(1);
    expect(healthEvents[0]!.readTokens).toBe(400);
    expect(healthEvents[0]!.writeTokens).toBe(9000);
    expect(healthEvents[0]!.status).toBe('thrash');
    expect(warnings).toHaveLength(1);

    // 2. messages.create({ stream: true }) Gateway /v1/messages style usage (counts on message_delta).
    const s2 = await wrapped.messages.create({
      model: 'claude-sonnet-4-6',
      max_tokens: 128,
      messages: [{ role: 'user', content: 'hi' }],
      stream: true,
    });
    for await (const _ of s2 as AsyncIterable<unknown>) {
      // drain
    }
    expect(healthEvents).toHaveLength(2);
    expect(healthEvents[1]!.readTokens).toBe(8000);
    expect(healthEvents[1]!.status).toBe('hit');
    expect(warnings).toHaveLength(1);

    // 3. messages.stream(...) iterated AND followed by finalMessage() -> emits exactly ONCE!
    const ms1 = wrapped.messages.stream(
      deepFreeze({
        model: 'claude-sonnet-4-6',
        max_tokens: 128,
        system: 'Static sys',
        messages: [{ role: 'user', content: 'hi' }],
      }),
    );
    expect((seenStreamParams[0]!.system as Array<Record<string, unknown>>)[0]!.cache_control).toEqual({
      type: 'ephemeral',
    });
    const msEvents: unknown[] = [];
    for await (const ev of ms1 as AsyncIterable<unknown>) msEvents.push(ev);
    expect(msEvents).toEqual([startEv, deltaEv, stopEv]);
    const final1 = await ms1.finalMessage();
    expect(final1.id).toBe('msg_helper');
    expect(healthEvents).toHaveLength(3);
    expect(warnings).toHaveLength(2);

    // 4. messages.stream(...) consumed ONLY via finalMessage() (no iteration).
    const ms2 = wrapped.messages.stream({
      model: 'claude-sonnet-4-6',
      max_tokens: 128,
      messages: [{ role: 'user', content: 'hi' }],
    });
    const final2 = await ms2.finalMessage();
    expect(final2.id).toBe('msg_helper');
    expect(healthEvents).toHaveLength(4);
    expect(healthEvents[3]!.readTokens).toBe(300);
    expect(healthEvents[3]!.writeTokens).toBe(7000);
    expect(warnings).toHaveLength(3);
    ms2.abort();
    expect(abortSpy).toHaveBeenCalledTimes(1);
  });
});

describe('wrapGemini', () => {
  it('passively inspects models.generateContent and models.generateContentStream while preserving client API', async () => {
    const chunk1 = {
      text: 'Hello ',
      usageMetadata: {
        promptTokenCount: 10000,
        cachedContentTokenCount: 8000,
        candidatesTokenCount: 10,
      },
    };
    const chunk2 = {
      text: 'Gemini',
      usageMetadata: {
        promptTokenCount: 10000,
        cachedContentTokenCount: 8000,
        candidatesTokenCount: 25,
      },
    };
    const syncResponse = {
      text: 'Done',
      usageMetadata: {
        promptTokenCount: 5000,
        cachedContentTokenCount: 4000,
        candidatesTokenCount: 50,
      },
    };

    const fakeGemini = {
      apiKey: 'AIza-fake',
      models: {
        countTokens: async () => ({ totalTokens: 123 }),
        generateContent: async (params: { model: string; contents: string }) => {
          if (params.contents === 'no-meta') {
            return { text: 'plain' };
          }
          return syncResponse;
        },
        generateContentStream: async (_params: { model: string; contents: string }) => ({
          async *[Symbol.asyncIterator]() {
            yield chunk1;
            yield chunk2;
          },
        }),
      },
    };

    const healthEvents: ProviderCacheHealth[] = [];
    const warnings: CacheThrashWarning[] = [];
    const wrapped = wrapGemini(fakeGemini, {
      onCacheHealth: (h) => healthEvents.push(h),
      warnOnCacheThrash: { context: 'gemini-test', onWarning: (w) => warnings.push(w) },
    });

    // 1. Non-streaming generateContent
    const res = await wrapped.models.generateContent({
      model: 'gemini-2.5-flash',
      contents: 'hello',
    });
    expect(res).toBe(syncResponse);
    expect(healthEvents).toHaveLength(1);
    expect(healthEvents[0]).toEqual({
      readTokens: 4000,
      writeTokens: 0,
      status: 'hit',
      savedUsd: null,
      hitRatio: 0.8,
      isThrashing: false,
    });
    expect(warnings).toHaveLength(0);

    // 2. Non-streaming without usageMetadata safely no-ops
    const plain = await wrapped.models.generateContent({
      model: 'gemini-2.5-flash',
      contents: 'no-meta',
    });
    expect(plain).toEqual({ text: 'plain' });
    expect(healthEvents).toHaveLength(1);

    // 3. Streaming generateContentStream emits health ONCE on completion and yields unmodified chunks
    const stream = await wrapped.models.generateContentStream({
      model: 'gemini-2.5-flash',
      contents: 'stream me',
    });
    expect(healthEvents).toHaveLength(1);
    const received: unknown[] = [];
    for await (const c of stream as AsyncIterable<unknown>) received.push(c);
    expect(received).toHaveLength(2);
    expect(received[0]).toBe(chunk1);
    expect(received[1]).toBe(chunk2);
    expect(healthEvents).toHaveLength(2);
    expect(healthEvents[1]).toEqual({
      readTokens: 8000,
      writeTokens: 0,
      status: 'hit',
      savedUsd: null,
      hitRatio: 0.8,
      isThrashing: false,
    });

    // 4. Unrelated client/models members preserved transparently
    expect(wrapped.apiKey).toBe('AIza-fake');
    expect(await wrapped.models.countTokens()).toEqual({ totalTokens: 123 });
    expect(wrapped.models).toBe(wrapped.models);
  });

  it('actively canonicalizes tools / functionDeclarations and warns on volatile systemInstruction without mutating caller inputs', async () => {
    const seenGenerateParams: Array<Record<string, unknown>> = [];
    const seenStreamParams: Array<Record<string, unknown>> = [];
    const fakeGemini = {
      models: {
        generateContent: async (params: Record<string, unknown>) => {
          seenGenerateParams.push(params);
          return {
            text: 'ok',
            usageMetadata: { promptTokenCount: 4000, cachedContentTokenCount: 3000 },
          };
        },
        generateContentStream: async (params: Record<string, unknown>) => {
          seenStreamParams.push(params);
          return {
            async *[Symbol.asyncIterator]() {
              yield {
                text: 'hi',
                usageMetadata: { promptTokenCount: 4000, cachedContentTokenCount: 3000 },
              };
            },
          };
        },
      },
    };

    const volatileEvents: string[][] = [];
    const wrapped = wrapGemini(fakeGemini, {
      onVolatileWarning: (markers) => volatileEvents.push(markers),
    });

    const frozenParams = deepFreeze({
      model: 'gemini-2.5-flash',
      contents: 'Explain prompt caching',
      config: {
        systemInstruction:
          'You are an assistant. Current date: 2026-12-18T12:00:00Z request_id=abc',
        tools: [
          { googleSearch: {} },
          {
            functionDeclarations: [
              {
                name: 'zeta_lookup',
                parameters: {
                  type: 'OBJECT',
                  properties: { z: { type: 'STRING' }, a: { type: 'NUMBER' } },
                  required: ['z', 'a'],
                },
              },
              { name: 'alpha_lookup', description: 'Lookup alpha' },
            ],
          },
        ],
      },
    });

    await wrapped.models.generateContent(frozenParams);
    expect(volatileEvents).toEqual([['iso_date', 'request_id']]);
    const sentCfg = seenGenerateParams[0]!.config as {
      tools: Array<{ functionDeclarations?: Array<{ name: string; parameters?: { properties: Record<string, unknown> } }> }>;
    };
    expect(Object.keys(sentCfg.tools[0]!)).toEqual(['functionDeclarations']);
    expect(sentCfg.tools[0]!.functionDeclarations!.map((d) => d.name)).toEqual([
      'alpha_lookup',
      'zeta_lookup',
    ]);
    expect(Object.keys(sentCfg.tools[0]!.functionDeclarations![1]!.parameters!.properties)).toEqual([
      'a',
      'z',
    ]);

    const stream = await wrapped.models.generateContentStream(frozenParams);
    for await (const _ of stream as AsyncIterable<unknown>) {
      // drain
    }
    const streamCfg = seenStreamParams[0]!.config as {
      tools: Array<{ functionDeclarations?: Array<{ name: string }> }>;
    };
    expect(streamCfg.tools[0]!.functionDeclarations!.map((d) => d.name)).toEqual([
      'alpha_lookup',
      'zeta_lookup',
    ]);

    // Opting out with canonicalizeTools: false preserves original tool order
    const seenOptOut: Array<Record<string, unknown>> = [];
    const optOutWrapped = wrapGemini(
      {
        models: {
          generateContent: async (params: Record<string, unknown>) => {
            seenOptOut.push(params);
            return { text: 'ok' };
          },
        },
      },
      { canonicalizeTools: false },
    );
    await optOutWrapped.models.generateContent(frozenParams);
    const optOutCfg = seenOptOut[0]!.config as {
      tools: Array<Record<string, unknown>>;
    };
    expect(Object.keys(optOutCfg.tools[0]!)).toEqual(['googleSearch']);
  });
});

describe('prepareGeminiCache', () => {
  it('canonicalizes tools / functionDeclarations with byte-for-byte parity to Python and never mutates caller input', () => {
    expect(prepareGeminiCache).toBe(standalonePrepareGeminiCache);

    const payload = deepFreeze({
      model: 'gemini-2.5-flash',
      systemInstruction: 'Static system instructions for repository analysis.',
      tools: [
        { googleSearch: {} },
        {
          functionDeclarations: [
            {
              name: 'zeta',
              description: 'Zeta tool',
              parameters: {
                type: 'OBJECT',
                required: ['z_arg', 'a_arg'],
                properties: {
                  z_arg: { type: 'STRING' },
                  a_arg: { type: 'NUMBER', enum: [3, 1, 2] },
                },
              },
            },
            {
              name: 'alpha',
              description: 'Alpha tool',
            },
          ],
        },
      ],
      contents: [{ role: 'user', parts: [{ text: 'Hello' }] }],
    });

    const prepared = prepareGeminiCache(payload);
    expect(prepared.warnings).toEqual([]);
    expect(prepared.volatileMarkers).toEqual([]);
    expect(prepared.cachedContent).toBeNull();

    // Cross-language golden canonical JSON (identical byte-for-byte in Python test_prepare_gemini_cache_parity).
    const expectedToolsJson =
      '[{"functionDeclarations":[{"description":"Alpha tool","name":"alpha"},' +
      '{"description":"Zeta tool","name":"zeta","parameters":{"properties":' +
      '{"a_arg":{"enum":[3,1,2],"type":"NUMBER"},"z_arg":{"type":"STRING"}},' +
      '"required":["z_arg","a_arg"],"type":"OBJECT"}}]},{"googleSearch":{}}]';
    expect(JSON.stringify(prepared.payload.tools)).toBe(expectedToolsJson);
  });

  it('detects volatile timestamps, UUIDs, and markers inside systemInstruction and system_instruction', () => {
    const callbacks: string[][] = [];
    const prepared = prepareGeminiCache(
      {
        model: 'gemini-2.5-flash',
        system_instruction: {
          role: 'user',
          parts: [
            { text: 'Static rules.' },
            {
              text: 'Generated 2026-12-18T14:22:01Z trace 550e8400-e29b-41d4-a716-446655440000 session_id=s1',
            },
          ],
        },
      },
      { onVolatileWarning: (m) => callbacks.push(m) },
    );

    expect(prepared.volatileMarkers).toEqual(['iso_date', 'uuid', 'session_id']);
    expect(callbacks).toEqual([['iso_date', 'uuid', 'session_id']]);
    expect(prepared.warnings).toHaveLength(1);
    const w: GeminiCacheWarning = prepared.warnings[0]!;
    expect(w.code).toBe('volatile_system_instruction');
    expect(w.markers).toEqual(['iso_date', 'uuid', 'session_id']);
  });

  it('builds safe CachedContent payloads with default 3600s TTL, >24h clamping, and invalid TTL recovery', () => {
    const base = {
      model: 'gemini-2.5-flash',
      systemInstruction: 'You are a deterministic code reviewer.',
      tools: [
        {
          functionDeclarations: [
            { name: 'b_tool', description: 'B' },
            { name: 'a_tool', description: 'A' },
          ],
        },
      ],
      contents: 'Shared codebase context',
    };

    // 1. Default TTL ("3600s") when buildCachedContent: true and ttl omitted -> emits ttl_defaulted warning
    const defaulted = prepareGeminiCache(base, { buildCachedContent: true });
    expect(defaulted.cachedContent).toEqual({
      contents: [{ parts: [{ text: 'Shared codebase context' }], role: 'user' }],
      model: 'gemini-2.5-flash',
      systemInstruction: { parts: [{ text: 'You are a deterministic code reviewer.' }] },
      tools: [
        {
          functionDeclarations: [
            { description: 'A', name: 'a_tool' },
            { description: 'B', name: 'b_tool' },
          ],
        },
      ],
      ttl: '3600s',
    });
    expect(defaulted.warnings.map((w) => w.code)).toEqual(['ttl_defaulted']);
    expect(defaulted.warnings[0]!.appliedTtl).toBe('3600s');

    // Cross-language golden CachedContent JSON (verified byte-for-byte in Python!).
    const expectedCachedContentJson =
      '{"contents":[{"parts":[{"text":"Shared codebase context"}],"role":"user"}],' +
      '"model":"gemini-2.5-flash",' +
      '"systemInstruction":{"parts":[{"text":"You are a deterministic code reviewer."}]},' +
      '"tools":[{"functionDeclarations":[{"description":"A","name":"a_tool"},{"description":"B","name":"b_tool"}]}],' +
      '"ttl":"3600s"}';
    expect(JSON.stringify(defaulted.cachedContent)).toBe(expectedCachedContentJson);

    // 2. Valid explicit TTL within 24h ("2h" -> "7200s") -> no TTL warning
    const explicit = prepareGeminiCache(base, {
      buildCachedContent: true,
      ttl: '2h',
      displayName: 'repo-context-v1',
    });
    expect(explicit.cachedContent!.ttl).toBe('7200s');
    expect(explicit.cachedContent!.displayName).toBe('repo-context-v1');
    expect(explicit.warnings).toEqual([]);

    // 3. TTL exceeding 24h ("48h" or 100000s) -> clamped to "86400s" with warning
    const clamped = prepareGeminiCache(base, { ttl: '48h' });
    expect(clamped.cachedContent!.ttl).toBe('86400s');
    expect(clamped.warnings).toHaveLength(1);
    expect(clamped.warnings[0]!.code).toBe('ttl_clamped_max_24h');
    expect(clamped.warnings[0]!.originalTtl).toBe('48h');
    expect(clamped.warnings[0]!.appliedTtl).toBe('86400s');

    // 4. Invalid / non-positive TTL -> defaulted to "3600s" with warning
    const invalid = prepareGeminiCache(base, { buildCachedContent: true, ttl: -5 });
    expect(invalid.cachedContent!.ttl).toBe('3600s');
    expect(invalid.warnings[0]!.code).toBe('ttl_invalid_defaulted');
  });
});
