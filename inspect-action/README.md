# tokentrimmer/cost-gate-action

Gate your pull requests on **projected LLM cost changes**. The action runs
`tt inspect --cost-diff` over the PR diff, posts a sticky comment with the
per-call cost delta, and (optionally) fails the check when a change would make
your LLM calls more expensive.

> **Which `uses:` ref?** `tokentrimmer/cost-gate-action` is the intended
> standalone repo for this action once it's published to the Marketplace — it
> does **not** exist yet. Until then the action ships inside the monorepo, so
> consume it via the subpath form:
> `uses: TokenTrimmer/tokentrimmer/inspect-action@<commit-SHA>`. Pin the action
> itself to an immutable full commit SHA, not a mutable branch or tag. The
> `tokentrimmer/cost-gate-action@v1` snippets below are written against the
> future standalone repo; swap in the subpath SHA to run the action today.

It works by reading the model identifiers (`model = "..."`, `"model": "..."`,
etc.) added and removed in `git diff <base> -- <path>`, pricing each against
TokenTrimmer's local model catalog, and reporting the net projected per-call
cost change. Swapping `gpt-4o` → `gpt-4o-mini` shows up as a saving; adding an
expensive model shows up as a regression. No network, no hosted account
required.

## Quick start

```yaml
# .github/workflows/cost-gate.yml
name: Cost gate

on:
  pull_request:

permissions:
  contents: read
  pull-requests: write # required for the PR comment

jobs:
  cost-gate:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@34e114876b0b11c390a56381ad16ebd13914f8d5 # v4
        with:
          fetch-depth: 0 # needed so the base ref is available for the diff
      # Until the standalone repo is published, use the monorepo subpath:
      #   uses: TokenTrimmer/tokentrimmer/inspect-action@c7f2a83ba65a8df9e0680c9d7c49046724144b03
      - uses: TokenTrimmer/tokentrimmer/inspect-action@c7f2a83ba65a8df9e0680c9d7c49046724144b03
        with:
          path: .
          fail-on-cost-increase: true
```

That's it. On every pull request the action diffs your working tree against the
PR's base, prices the model changes, posts a comment like:

> ## 💸 TokenTrimmer cost-diff
>
> ⚠️ **Projected cost increase: +$0.007050/call** (standard profile: 1000 in / 500 out)
>
> | Model | Provider | +added | −removed | $/call (std) |
> |---|---|--:|--:|--:|
> | `gpt-4o` | openai | 1 | 0 | $0.007500 |
> | `gpt-4o-mini` | openai | 0 | 1 | $0.000450 |

…and fails the check if the net change is an increase.

For release evidence, the install step logs the resolved immutable
`tt-version` commit and the SHA-256 of the resulting local `tt` binary. Keep
that job output with the reviewed action/source pin; it identifies this
source-built binary but is not a substitute for a separately signed release
archive.

[`source-build-contract.json`](./source-build-contract.json) is the checked-in
sync record for the default CLI source repository/revision and the supported
`locked_source_build` delivery model. CI requires the action default and all
usable monorepo examples in this README to match it. Its
`signed_release_artifact: false` field is deliberate: it does not attest a
GitHub Release, a crates.io package, or a downloadable binary. A reviewed
release-to-SHA record and a signed/checksum-verified artifact remain separate
release-owner evidence.

> **Note:** `fetch-depth: 0` on `actions/checkout` is required so the base ref
> is present in the local git history for the diff.

## Inputs

| Name | Default | Description |
|---|---|---|
| `path` | `.` | Path to scope the cost diff to, relative to repo root. |
| `base-ref` | PR base SHA, else `HEAD` | Base git ref to diff the working tree against. |
| `fail-on-cost-increase` | `true` | Fail the check on a projected per-call cost increase. Set `false` to report only. |
| `budget-file` | `''` | Optional path to `.tokentrimmer/budgets.toml` declaring per-glob `max_call_usd` ceilings and a global `max_pr_delta_usd` cap. |
| `comment` | `true` | Post/update a sticky PR comment with the cost-diff report (pull requests only). |
| `github-token` | `${{ github.token }}` | Token used to post the PR comment. |
| `tt-version` | `c7f2a83ba65a8df9e0680c9d7c49046724144b03` | Immutable 40-character TokenTrimmer commit SHA used to build the CLI in source-build mode. Mutable branch/tag refs and `latest` are rejected. |
| `cli-package` | `tt-inspect-cli` | Cargo package built in source-build mode (`tt-inspect-cli` for the fast, lightweight standalone `tt-inspect` binary, or `tt-cli` for legacy pins). |
| `release-tag` | `''` | Optional GitHub Release tag (e.g. `inspect-v0.12.0`) serving prebuilt `tt-inspect` binaries for ~2s CI installs. Requires `release-sha256` to fail closed on archive verification. |
| `release-sha256` | `''` | Required 64-character hex SHA-256 digest of the downloaded `tt-inspect` archive when `release-tag` is set. |
| `include-findings` | `true` | Also run Inspect static-analysis rules (`--format markdown --no-color`) and append a collapsible findings summary to the sticky PR comment and job step summary without gating the cost-diff check. |
| `include-fix-preview` | `true` | Include a collapsible `--fix-dry-run` unified diff preview (bounded to 150 lines) in the sticky PR comment and job step summary when deterministic autofixable findings are detected. |
| `emit-annotations` | `true` | Emit native GitHub Actions inline PR diff annotations (`::error` for critical/high, `::warning` for medium/low, capped at 50 annotations) from JSON findings — works on private repositories with zero GHAS license required. |
| `changed-only` | `true` | When `true` and a PR/explicit `base-ref` is available, pass `--changed-only <base-ref>` to static-analysis findings, inline annotations, `--fix-dry-run` previews, and SARIF scans so output focuses strictly on PR-touched lines. Set `false` for full-repo scans. |
| `upload-sarif` | `false` | Also run the Inspect static-analysis rules over `path` and upload the results as SARIF 2.1.0 to the Code Scanning / Security tab. Requires `permissions: security-events: write`. |
| `sarif-fail-on` | `critical` | With `upload-sarif: true`, the minimum finding severity that fails the job (`low`\|`medium`\|`high`\|`critical`). SARIF is still produced/uploaded regardless. |

## Outputs

| Name | Description |
|---|---|
| `cost-gate` | `passed` or `failed` based on the projected per-call cost change. |
| `base-ref` | The base git ref the working tree was diffed against. |
| `findings-gate` | With `upload-sarif: true`, `passed`/`failed` based on whether any finding met `sarif-fail-on`. Empty when SARIF is disabled. |

## Fast prebuilt binary (~2s)

To skip compiling Rust in CI, pass a published `tt-inspect` release tag (for
example `inspect-v0.12.0`) together with the exact 64-character SHA-256 digest
for your runner's archive from that release's `SHA256SUMS.txt`. Verification is
fail-closed: a missing or mismatched `release-sha256` aborts the step before
extracting the archive.

```yaml
      - uses: TokenTrimmer/tokentrimmer/inspect-action@c7f2a83ba65a8df9e0680c9d7c49046724144b03
        with:
          path: .
          release-tag: inspect-v0.12.0
          release-sha256: b887665dd9008a91296a416757c13cea0af4387bf7add87de84c7d3ea9f96301
          changed-only: 'true'
          include-findings: true
          include-fix-preview: true
```

Or install `tt-inspect` locally via [`scripts/install-inspect.sh`](../scripts/install-inspect.sh):

```bash
curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/tokentrimmer/tokentrimmer/main/scripts/install-inspect.sh | bash
```

## SARIF / Code Scanning (opt-in)

Set `upload-sarif: true` to additionally run the Inspect static-analysis rules
and surface findings in the GitHub **Security → Code Scanning** tab plus inline
PR annotations. This is independent of the cost-diff gate above.

```yaml
permissions:
  contents: read
  pull-requests: write   # cost-diff comment
  security-events: write # required to upload SARIF

jobs:
  inspect:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@34e114876b0b11c390a56381ad16ebd13914f8d5 # v4
        with:
          fetch-depth: 0
      # Monorepo subpath today (pin to an immutable action commit):
      # TokenTrimmer/tokentrimmer/inspect-action@c7f2a83ba65a8df9e0680c9d7c49046724144b03
      - uses: TokenTrimmer/tokentrimmer/inspect-action@c7f2a83ba65a8df9e0680c9d7c49046724144b03
        with:
          path: .
          upload-sarif: true
          sarif-fail-on: high   # gate on high+; upload everything
```

Under the hood the action runs `tt inspect --format sarif > results.sarif` and
uploads it with `github/codeql-action/upload-sarif`. The CLI emits clean SARIF
2.1.0 to stdout (severity → SARIF level: critical/high → `error`, medium →
`warning`, low → `note`); the finding's confidence and fix hint ride along in
each result's `properties`.

On **fork-contributor PRs** the token is read-only and cannot upload SARIF:
the upload step warns-and-continues (it never red-Xes the job), and the
`sarif-fail-on` findings gate is still applied independently from the generated
SARIF — so gating keeps working even when the Security-tab upload is denied.

## Report-only mode

Want the comment without blocking merges? Set `fail-on-cost-increase: false`:

```yaml
      # Or, from the monorepo today:
      #   uses: TokenTrimmer/tokentrimmer/inspect-action@c7f2a83ba65a8df9e0680c9d7c49046724144b03
      - uses: TokenTrimmer/tokentrimmer/inspect-action@c7f2a83ba65a8df9e0680c9d7c49046724144b03
        with:
          fail-on-cost-increase: false
```

The action still posts the cost delta comment and writes the report to the job
step summary, but never fails the check.

## Fork-PR / read-only token note

On pull requests opened from a **fork**, GitHub gives the workflow a read-only
`GITHUB_TOKEN`, so the action cannot post or update the PR comment. This is by
design and is **not** a failure: the comment step warns and continues, the
cost-diff report is still written to the **job step summary**, and the
pass/fail gate (`fail-on-cost-increase`) is decided independently — so the gate
keeps working even when commenting is denied. Set `comment: false` to skip the
comment step entirely. To get comments on fork PRs, run the gate from a
`pull_request_target` workflow (note the
[security implications](https://securitylab.github.com/research/github-actions-preventing-pwn-requests/))
or post via a separate workflow with a write-scoped token.

## How costs are projected

Real prompt sizes aren't recoverable from source, so each model change is priced
against a fixed **standard profile** (1,000 input tokens / 500 output tokens)
using TokenTrimmer's local pricing catalog. The *delta between models* is what
matters — the absolute per-call figure is a comparable yardstick, not a billing
estimate. Models not in the catalog are listed but excluded from the total.

## License

Apache 2.0. Same as `tokentrimmer/tokentrimmer`.
