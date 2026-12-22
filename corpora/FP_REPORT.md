# How accurate the Inspect rules are

Measured on 2026-12-22. Fixtures show that a rule does what it was written to do. Only real code shows whether its findings are worth reading, so that comes first.

## Real repositories

The ten default rules, run on the default branch of each repository with test files skipped. One reviewer (Claude) read every finding in context.

| Set | Repositories | Findings | Correct |
|---|---:|---:|---:|
| Tuning: used while writing the rules | 26 | 24 | 24 |
| Holdout: scanned once, after the rules were finished | 8 | 125 | 117 |

The eight wrong findings were all in `*.test-d.ts` files, which are type tests that never send a request. The scanner now skips those files. The holdout has been used, so the next measurement needs new repositories.

What these numbers do not show:

- 124 of the 125 holdout findings are in one repository, `vercel/ai`. Six of the eight had none.
- 143 of the 149 findings come from `model-deprecated` and the other 6 from `openai-stream-missing-include-usage`. The other eight rules reported nothing on these repositories. Their accuracy on real code is unknown; they rest on vendor documentation and fixtures.

For comparison, v0.12.0 ran 45 rules by default. On 17 of the tuning repositories, 17% of its high and critical findings in shipped code were correct (124 findings read by hand), and 16 of the 17 failed at `--fail-on high`. On the holdout it reported 795 findings and failed 7 of 8. With the ten default rules, 4 of all 34 repositories fail.

## Files found by code search

586 files picked by searching GitHub for the calls the rules look at, so they are not typical code. 218 findings: 197 from `model-deprecated` and 21 from `openai-stream-missing-include-usage`.

- 30 random `model-deprecated` findings were read. All looked right.
- All 21 streaming findings were read. 19 are right. Two use a client whose endpoint is not visible in the file.
- The other rules were silent. Files that looked like misses for `cache-anthropic-prompt-cache-missing` and `openai-reasoning-deprecated-max-tokens` were read, and none was a real miss.

## Fixtures

`./scripts/measure-fp-rate.sh`, every rule. TP and FN count `should-detect` files, FP and TN count `should-not-detect` files. `config-no-agents-md` judges a whole repository, so this one-file check cannot trigger it; `rule_fixtures.rs` covers it.

| rule | TP | FN | FP | TN | precision | recall | FP rate | status |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| agent-no-termination-condition | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| agent-runaway-loop-tripwire | 6 | 0 | 0 | 15 | 100% | 100% | 0% | ok |
| agent-sdk-unbounded-turns-or-budget | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| anthropic-effort-max-or-high | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| cache-anthropic-below-min-tokens | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| cache-anthropic-breakpoint-overflow | 6 | 0 | 0 | 11 | 100% | 100% | 0% | ok |
| cache-anthropic-prompt-cache-missing | 5 | 0 | 0 | 11 | 100% | 100% | 0% | ok |
| cache-anthropic-tools-not-cached | 5 | 0 | 0 | 12 | 100% | 100% | 0% | ok |
| cache-anthropic-ttl-order-invalid | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| cache-gemini-context-cache-missing | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| cache-non-deterministic-tools | 8 | 0 | 0 | 12 | 100% | 100% | 0% | ok |
| cache-openai-prompt-cache-eligible | 5 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| cache-openai-prompt-cache-key-missing | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| cache-openai-prompt-cache-retention-eligible | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| cache-openai-volatile-prompt-cache-key | 6 | 0 | 0 | 12 | 100% | 100% | 0% | ok |
| config-agents-md-contains-secrets | 5 | 0 | 0 | 11 | 100% | 100% | 0% | ok |
| config-agents-md-too-long | 5 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| config-no-agents-md | 0 | 5 | 0 | 10 | n/a | 0% | 0% | ok |
| conversation-unbounded-history | 5 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| gemini-cached-content-excessive-ttl | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| inline-data-offload-candidate | 6 | 0 | 0 | 12 | 100% | 100% | 0% | ok |
| langgraph-recursion-limit-unbounded | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| lib-anthropic-sdk-no-cache-control | 5 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| mcp-tool-schema-bloat | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| mcp-unfiltered-list-tools-passthrough | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| model-deprecated | 9 | 0 | 0 | 11 | 100% | 100% | 0% | ok |
| model-flagship-for-classification | 5 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| model-flagship-for-extraction | 5 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| model-reasoning-effort-default-high | 7 | 0 | 0 | 13 | 100% | 100% | 0% | ok |
| model-thinking-budget-excessive | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| openai-reasoning-deprecated-max-tokens | 6 | 0 | 0 | 11 | 100% | 100% | 0% | ok |
| openai-responses-store-default-true | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| openai-responses-unbounded-tool-calls | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| openai-stream-missing-include-usage | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| openai-web-search-high-context-size | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| output-n-greater-than-one | 6 | 0 | 0 | 12 | 100% | 100% | 0% | ok |
| output-no-max-tokens | 5 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| prompt-bloated-system | 5 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| prompt-dynamic-prefix-breaks-cache | 5 | 0 | 0 | 16 | 100% | 100% | 0% | ok |
| prompt-no-output-constraint | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| prompt-verbose-few-shot | 5 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| prompt-volatile-in-system-prompt | 9 | 0 | 0 | 12 | 100% | 100% | 0% | ok |
| raw-document-to-vision-model | 6 | 0 | 0 | 13 | 100% | 100% | 0% | ok |
| vercel-ai-anthropic-cache-missing | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |
| vercel-ai-unbounded-tool-steps | 6 | 0 | 0 | 10 | 100% | 100% | 0% | ok |

## Bundled samples

`./scripts/measure-fp-rate.sh --corpus corpora/samples` and `--corpus corpora/vendor`. No default rule flags more than 5% of either set. `model-deprecated` is left out of this check: the files are pinned, so the models in them retire over time and the findings are true.
