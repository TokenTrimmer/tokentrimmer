import { describe, expect, it, vi } from 'vitest';
import type { ChatCompletionTool } from 'openai/resources/chat/completions';
import {
  TokenTrimmer,
  canonicalizeTools,
  classifyProviderCacheStatus,
  extractProviderCacheHealth,
  metaFromHeaders,
  providerCacheHealthFromStream,
  warnOnCacheThrash,
  type CacheThrashWarning,
  type ProviderCacheHealth,
} from '../src/index.js';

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
