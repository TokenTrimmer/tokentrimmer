#!/bin/sh
# Smoke-test the packaged native executable, not the build tree. No provider traffic.
set -eu
archive=${1:?usage: sh scripts/check-inspect-archive.sh PATH-TO-TRUSTED-NATIVE-ARCHIVE}
root=$(CDPATH='' cd "$(dirname "$0")/.." && pwd)
sandbox=$(mktemp -d)
trap 'rm -rf "$sandbox"' EXIT
export HOME="$sandbox/home"
mkdir -p "$HOME/.local/bin" "$sandbox/project"
tar -xzf "$archive" -C "$HOME/.local/bin" tt-inspect
fixture="$root/crates/inspect-rules-tier1/tests/rules/output-no-max-tokens/should-detect/01_openai_no_max.py"
cp "$fixture" "$sandbox/project/private.py"
cd "$sandbox/project"
export PATH=/usr/bin:/bin
identity=$("$HOME/.local/bin/tt-inspect" --version)
printf '%s\n' "$identity" | grep 'review format v1'
if [ -n "${2:-}" ]; then
    printf '%s\n' "$identity" | grep -F "source $2;"
fi
export PATH="$HOME/.local/bin:$PATH"
tt-inspect . --format markdown --fail-on none > ../scan.md
grep -q 'output-no-max-tokens' ../scan.md
tt-inspect . --fix-dry-run --fail-on none > ../patch
tt-inspect . --format review --fail-on none > ../review.json
grep -q '"output-no-max-tokens": 1' ../review.json
if grep -q 'private.py' ../review.json; then exit 1; fi
if tt-inspect . --format review --fix > ../bad 2>&1; then exit 1; fi
cmp private.py "$fixture"
test "$(ls -A)" = private.py
tt-inspect init --advisory --annotations-only
test -f .tokentrimmer/budgets.toml
test -f .github/workflows/tokentrimmer-inspect.yml
