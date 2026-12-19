import { describe, expect, it } from 'vitest';
// Importing the base client here (alongside the Vercel adapter) proves the whole
// package graph loads WITHOUT the optional `ai` package installed — this test
// suite runs in an env where `ai` is absent (it is an optional peer dep).
import { TokenTrimmer } from '../src/index.js';
import * as semconv from '../src/semconv.js';
import type { AttributeValue } from '../src/semconv.js';
import {
  BudgetExceededError,
  extractVercelCacheHealth,
  prepareVercelAnthropicCache,
  recordTokenTrimmerCost,
  TokenTrimmerRunCost,
} from '../src/vercel.js';
import type { CacheThrashWarning, ProviderCacheHealth, RecordingSpan } from '../src/vercel.js';

// The gateway's cost/savings response headers, as the Vercel AI SDK surfaces
// them on `result.response.headers` (a plain record of raw HTTP headers).
const TT_HEADERS: Record<string, string> = {
  'x-tokentrimmer-trace-id': 'trace-1',
  'x-tokentrimmer-provider': 'anthropic',
  'x-tokentrimmer-model-used': 'claude-haiku-4-5',
  'x-tokentrimmer-cost-usd': '0.0034',
  'x-tokentrimmer-baseline-cost-usd': '0.02',
  'x-tokentrimmer-saved-usd': '0.0166',
  'x-tokentrimmer-cache': 'miss',
  'x-tokentrimmer-route-matched': 'cheap-route',
};

/** A `generateText`-shaped result (response + usage are plain objects). */
function generateTextResult(headers: Record<string, string> = TT_HEADERS) {
  return {
    text: 'hi',
    usage: { inputTokens: 10, outputTokens: 20, totalTokens: 30 },
    response: { id: 'r1', modelId: 'claude-haiku-4-5', headers },
  };
}

/** A `streamText`-shaped result (response + usage are Promises). */
function streamTextResult(headers: Record<string, string> = TT_HEADERS) {
  return {
    usage: Promise.resolve({ inputTokens: 5, outputTokens: 7 }),
    response: Promise.resolve({ id: 'r2', headers }),
  };
}

/** A capturing span with the full OTel `setAttributes` fast-path. */
class FakeSpan implements RecordingSpan {
  attributes: Record<string, AttributeValue> = {};
  recording = true;
  isRecording(): boolean {
    return this.recording;
  }
  setAttribute(key: string, value: AttributeValue): this {
    this.attributes[key] = value;
    return this;
  }
  setAttributes(attributes: Record<string, AttributeValue>): this {
    Object.assign(this.attributes, attributes);
    return this;
  }
}

/** A span exposing only `setAttribute` (exercises the per-key fallback path). */
class SetAttributeOnlySpan implements RecordingSpan {
  attributes: Record<string, AttributeValue> = {};
  setAttribute(key: string, value: AttributeValue): this {
    this.attributes[key] = value;
    return this;
  }
}

describe('recordTokenTrimmerCost', () => {
  it('records semconv attributes from a generateText result onto the span', async () => {
    const span = new FakeSpan();
    const rec = await recordTokenTrimmerCost(generateTextResult(), { span });
    expect(rec).not.toBeNull();

    // Parsed meta (reused from the base SDK's header extraction).
    expect(rec!.meta.savedUsd).toBe(0.0166);
    expect(rec!.meta.route).toBe('cheap-route');

    // Cost/savings semconv attributes recorded on the span.
    expect(span.attributes[semconv.GEN_AI_SYSTEM]).toBe('anthropic');
    expect(span.attributes[semconv.GEN_AI_PROVIDER_NAME]).toBe('anthropic');
    expect(span.attributes[semconv.GEN_AI_RESPONSE_MODEL]).toBe('claude-haiku-4-5');
    expect(span.attributes[semconv.TT_COST_USD]).toBe(0.0034);
    expect(span.attributes[semconv.TT_SAVED_USD]).toBe(0.0166);
    expect(span.attributes[semconv.TT_CACHE]).toBe('miss');
    expect(span.attributes[semconv.TT_ROUTE]).toBe('cheap-route');
    expect(span.attributes[semconv.TT_TRACE_ID]).toBe('trace-1');
    // Token counts folded in from result.usage (not carried on headers).
    expect(span.attributes[semconv.GEN_AI_USAGE_INPUT_TOKENS]).toBe(10);
    expect(span.attributes[semconv.GEN_AI_USAGE_OUTPUT_TOKENS]).toBe(20);
  });

  it('handles the streamText shape (response + usage are Promises)', async () => {
    const span = new FakeSpan();
    const rec = await recordTokenTrimmerCost(streamTextResult(), { span });
    expect(rec!.meta.costUsd).toBe(0.0034);
    expect(span.attributes[semconv.TT_COST_USD]).toBe(0.0034);
    expect(span.attributes[semconv.GEN_AI_USAGE_INPUT_TOKENS]).toBe(5);
    expect(span.attributes[semconv.GEN_AI_USAGE_OUTPUT_TOKENS]).toBe(7);
  });

  it('records via the per-key fallback when the span has no setAttributes', async () => {
    const span = new SetAttributeOnlySpan();
    await recordTokenTrimmerCost(generateTextResult(), { span });
    expect(span.attributes[semconv.TT_COST_USD]).toBe(0.0034);
    expect(span.attributes[semconv.GEN_AI_SYSTEM]).toBe('anthropic');
  });

  it('accepts a raw Headers instance and is header-case-insensitive', async () => {
    const span = new FakeSpan();
    const headers = new Headers({ 'X-TokenTrimmer-Cost-Usd': '0.5', 'X-TokenTrimmer-Provider': 'openai' });
    const rec = await recordTokenTrimmerCost(headers, { span });
    expect(rec!.meta.costUsd).toBe(0.5);
    expect(span.attributes[semconv.GEN_AI_SYSTEM]).toBe('openai');
  });

  it('degrades quietly on a non-gateway result (no TT headers → null, no span writes)', async () => {
    const span = new FakeSpan();
    const rec = await recordTokenTrimmerCost(
      { text: 'hi', usage: { inputTokens: 1 }, response: { headers: { 'content-type': 'application/json' } } },
      { span },
    );
    expect(rec).toBeNull();
    expect(Object.keys(span.attributes)).toHaveLength(0);
  });

  it('does not record when the span is not recording', async () => {
    const span = new FakeSpan();
    span.recording = false;
    const rec = await recordTokenTrimmerCost(generateTextResult(), { span });
    expect(rec).not.toBeNull(); // still parsed + returned
    expect(Object.keys(span.attributes)).toHaveLength(0); // but nothing written
  });

  it('recordSpan:false parses + returns without touching the span', async () => {
    const span = new FakeSpan();
    const rec = await recordTokenTrimmerCost(generateTextResult(), { span, recordSpan: false });
    expect(rec!.meta.costUsd).toBe(0.0034);
    expect(Object.keys(span.attributes)).toHaveLength(0);
  });

  it('does not throw when no span is provided and no OTel tracer is active', async () => {
    // `@opentelemetry/api` may be installed but there is no active recording span
    // here, so the best-effort active-span lookup resolves to a no-op.
    const rec = await recordTokenTrimmerCost(generateTextResult());
    expect(rec!.meta.costUsd).toBe(0.0034);
  });

  it('throws after a call exceeds postResponseBudgetUsd', async () => {
    await expect(
      recordTokenTrimmerCost(generateTextResult(), { postResponseBudgetUsd: 0.001 }),
    ).rejects.toBeInstanceOf(BudgetExceededError);
  });

  it('does not throw when observed call cost is within postResponseBudgetUsd', async () => {
    const rec = await recordTokenTrimmerCost(generateTextResult(), {
      postResponseBudgetUsd: 1.0,
    });
    expect(rec!.meta.costUsd).toBe(0.0034);
  });
});

describe('TokenTrimmerRunCost', () => {
  it('accumulates cost / savings / baseline across records', async () => {
    const run = new TokenTrimmerRunCost();
    const span = new FakeSpan();
    await run.record(generateTextResult(), { span });
    await run.record(generateTextResult(), { span });

    expect(run.attributedCalls).toBe(2);
    expect(run.totalCostUsd).toBeCloseTo(0.0068, 10);
    expect(run.totalSavedUsd).toBeCloseTo(0.0332, 10);
    expect(run.totalBaselineUsd).toBeCloseTo(0.04, 10);
  });

  it('ignores a result with no TokenTrimmer headers (no-op, totals unchanged)', async () => {
    const run = new TokenTrimmerRunCost();
    const rec = await run.record({ response: { headers: { 'content-type': 'text/plain' } } });
    expect(rec).toBeNull();
    expect(run.attributedCalls).toBe(0);
    expect(run.totalCostUsd).toBe(0);
  });

  it('throws after the record that tips observed run cost over budget', async () => {
    const run = new TokenTrimmerRunCost({ postResponseBudgetUsd: 0.005 });
    // First record: 0.0034 <= 0.005, OK.
    await run.record(generateTextResult());
    expect(run.totalCostUsd).toBeCloseTo(0.0034, 10);
    // Second record: 0.0068 > 0.005 → throws, carrying the accumulated total.
    let thrown: unknown;
    try {
      await run.record(generateTextResult());
    } catch (err) {
      thrown = err;
    }
    expect(thrown).toBeInstanceOf(BudgetExceededError);
    const budget = thrown as BudgetExceededError;
    expect(budget.limitUsd).toBe(0.005);
    expect(budget.totalCostUsd).toBeCloseTo(0.0068, 10);
    expect(run.totalCostUsd).toBeCloseTo(0.0068, 10);
  });

  it('reset() zeroes the totals for reuse', async () => {
    const run = new TokenTrimmerRunCost();
    await run.record(generateTextResult());
    expect(run.attributedCalls).toBe(1);
    run.reset();
    expect(run.attributedCalls).toBe(0);
    expect(run.totalCostUsd).toBe(0);
    expect(run.totalSavedUsd).toBe(0);
  });
});

describe('optional-dep independence', () => {
  it('constructs the base TokenTrimmer client with the ai package absent', () => {
    // If any part of the package graph statically imported `ai`, this module
    // would have failed to load (ai is not installed). Reaching here is proof.
    const client = new TokenTrimmer({ apiKey: 'tt_test' });
    expect(client).toBeInstanceOf(TokenTrimmer);
  });
});

function deepFreeze<T>(obj: T): T {
  if (obj !== null && typeof obj === 'object') {
    Object.freeze(obj);
    for (const val of Object.values(obj as Record<string, unknown>)) {
      deepFreeze(val);
    }
  }
  return obj;
}

describe('prepareVercelAnthropicCache', () => {
  it('attaches anthropic cacheControl, merges providerOptions cleanly, and canonicalizes tools without mutating inputs', () => {
    class FakeZodSchema {
      readonly kind = 'zod';
      parse(v: unknown) {
        return v;
      }
    }
    const zodSchema = new FakeZodSchema();
    const execZ = async () => 'z';
    const execA = async () => 'a';

    const original = deepFreeze({
      model: 'claude-sonnet-4-6',
      system: 'Static system instructions.',
      prompt: 'Summarize changes',
      providerOptions: {
        openai: { reasoningEffort: 'low' },
        anthropic: { sendReasoning: false },
      },
      tools: {
        zebra_tool: {
          description: 'Zebra',
          inputSchema: {
            type: 'object',
            properties: {
              z_field: { type: 'string' },
              a_field: { type: 'number' },
            },
            required: ['z_field', 'a_field'],
          },
          execute: execZ,
        },
        alpha_tool: {
          description: 'Alpha',
          inputSchema: zodSchema,
          execute: execA,
        },
      },
    });

    const prepared = prepareVercelAnthropicCache(original);
    // Unrelated providerOptions and anthropic options are preserved cleanly
    expect(prepared.providerOptions).toEqual({
      openai: { reasoningEffort: 'low' },
      anthropic: {
        sendReasoning: false,
        cacheControl: { type: 'ephemeral' },
      },
    });

    // Tools keys and nested plain schema keys are deterministically sorted
    expect(Object.keys(prepared.tools)).toEqual(['alpha_tool', 'zebra_tool']);
    expect(Object.keys(prepared.tools.zebra_tool.inputSchema.properties)).toEqual([
      'a_field',
      'z_field',
    ]);
    // Nested required array order preserved
    expect(prepared.tools.zebra_tool.inputSchema.required).toEqual(['z_field', 'a_field']);
    // Function handlers and non-plain schema class instances preserved by reference
    expect(prepared.tools.zebra_tool.execute).toBe(execZ);
    expect(prepared.tools.alpha_tool.execute).toBe(execA);
    expect(prepared.tools.alpha_tool.inputSchema).toBe(zodSchema);
    expect(prepared.tools.alpha_tool.inputSchema).toBeInstanceOf(FakeZodSchema);
  });

  it('supports 1h TTL, preserves existing cacheControl by default, allows override, and reports volatile markers', () => {
    const with1h = prepareVercelAnthropicCache(
      { model: 'claude-sonnet-4-6', prompt: 'hi' },
      { ttl: '1h' },
    );
    expect(with1h.providerOptions.anthropic.cacheControl).toEqual({
      type: 'ephemeral',
      ttl: '1h',
    });

    // Preserves existing cacheControl by default
    const existing = {
      model: 'claude-sonnet-4-6',
      providerOptions: { anthropic: { cacheControl: { type: 'ephemeral', ttl: '1h' } } },
    };
    const preserved = prepareVercelAnthropicCache(existing, { ttl: '5m' });
    expect(preserved.providerOptions.anthropic.cacheControl).toEqual({
      type: 'ephemeral',
      ttl: '1h',
    });

    // Allows overriding when preserveExistingCacheControl: false
    const replaced = prepareVercelAnthropicCache(existing, {
      ttl: '5m',
      preserveExistingCacheControl: false,
    });
    expect(replaced.providerOptions.anthropic.cacheControl).toEqual({ type: 'ephemeral' });

    // Supports canonicalizeTools: false and onVolatileWarning
    const warnings: string[][] = [];
    const optOut = prepareVercelAnthropicCache(
      {
        system: 'Today is 2026-12-18 session_id=abc',
        tools: { z: { description: 'z' }, a: { description: 'a' } },
      },
      { canonicalizeTools: false, onVolatileWarning: (m) => warnings.push(m) },
    );
    expect(Object.keys(optOut.tools)).toEqual(['z', 'a']);
    expect(warnings).toEqual([['iso_date', 'session_id']]);
  });
});

describe('extractVercelCacheHealth', () => {
  it('extracts Anthropic providerMetadata cache counts, classifies thrash, and triggers callbacks', () => {
    const healthEvents: ProviderCacheHealth[] = [];
    const warnings: CacheThrashWarning[] = [];

    const hit = extractVercelCacheHealth(
      {
        text: 'ok',
        usage: { inputTokens: 10000, outputTokens: 200 },
        providerMetadata: {
          anthropic: {
            cacheReadInputTokens: 9000,
            cacheCreationInputTokens: 0,
          },
        },
      },
      {
        onCacheHealth: (h) => healthEvents.push(h),
        warnOnCacheThrash: { context: 'vercel-anth', onWarning: (w) => warnings.push(w) },
      },
    );
    expect(hit).toEqual({
      readTokens: 9000,
      writeTokens: 0,
      status: 'hit',
      savedUsd: null,
      hitRatio: 1,
      isThrashing: false,
    });
    expect(healthEvents).toHaveLength(1);
    expect(warnings).toHaveLength(0);

    const thrash = extractVercelCacheHealth(
      {
        text: 'ok',
        providerMetadata: {
          anthropic: {
            cacheReadInputTokens: 500,
            cacheCreationInputTokens: 8000,
          },
        },
      },
      {
        onCacheHealth: (h) => healthEvents.push(h),
        warnOnCacheThrash: { context: 'vercel-anth', onWarning: (w) => warnings.push(w) },
      },
    );
    expect(thrash.status).toBe('thrash');
    expect(thrash.isThrashing).toBe(true);
    expect(thrash.readTokens).toBe(500);
    expect(thrash.writeTokens).toBe(8000);
    expect(thrash.hitRatio).toBeCloseTo(500 / 8500, 8);
    expect(healthEvents).toHaveLength(2);
    expect(warnings).toHaveLength(1);
    expect(warnings[0]!.message).toContain('[TokenTrimmer:vercel-anth]');
  });

  it('extracts AI SDK usage.cachedInputTokens and AI SDK v6 usage.inputTokenDetails', () => {
    const v5 = extractVercelCacheHealth({
      usage: { inputTokens: 10000, cachedInputTokens: 7500, outputTokens: 100 },
    });
    expect(v5).toEqual({
      readTokens: 7500,
      writeTokens: 0,
      status: 'hit',
      savedUsd: null,
      hitRatio: 0.75,
      isThrashing: false,
    });

    const v6 = extractVercelCacheHealth({
      usage: {
        inputTokens: 12000,
        inputTokenDetails: { cacheReadTokens: 200, cacheWriteTokens: 6000 },
      },
    });
    expect(v6.status).toBe('thrash');
    expect(v6.isThrashing).toBe(true);
    expect(v6.readTokens).toBe(200);
    expect(v6.writeTokens).toBe(6000);
  });

  it('extracts x-tokentrimmer-provider-cache-* response headers from results and raw Headers', () => {
    const fromResult = extractVercelCacheHealth({
      text: 'hi',
      response: {
        headers: {
          'x-tokentrimmer-provider-cache-read-tokens': '8000',
          'x-tokentrimmer-provider-cache-write-tokens': '0',
          'x-tokentrimmer-provider-cache-status': 'hit',
          'x-tokentrimmer-provider-cache-saved-usd': '0.0216',
        },
      },
    });
    expect(fromResult).toEqual({
      readTokens: 8000,
      writeTokens: 0,
      status: 'hit',
      savedUsd: 0.0216,
      hitRatio: 1,
      isThrashing: false,
    });

    const warnings: CacheThrashWarning[] = [];
    const fromHeaders = extractVercelCacheHealth(
      new Headers({
        'X-TokenTrimmer-Provider-Cache-Read-Tokens': '100',
        'X-TokenTrimmer-Provider-Cache-Write-Tokens': '5000',
        'X-TokenTrimmer-Provider-Cache-Status': 'thrash',
      }),
      { warnOnCacheThrash: { onWarning: (w) => warnings.push(w) } },
    );
    expect(fromHeaders.status).toBe('thrash');
    expect(fromHeaders.isThrashing).toBe(true);
    expect(warnings).toHaveLength(1);
  });

  it('returns clean empty health when no cache metadata or headers exist', () => {
    const empty = extractVercelCacheHealth({ text: 'plain', usage: { inputTokens: 100 } });
    expect(empty).toEqual({
      readTokens: null,
      writeTokens: null,
      status: null,
      savedUsd: null,
      hitRatio: null,
      isThrashing: false,
    });
  });
});
