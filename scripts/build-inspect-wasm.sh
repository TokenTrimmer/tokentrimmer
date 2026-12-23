#!/usr/bin/env bash
# Build the retired-model check for the browser.
#
#   scripts/build-inspect-wasm.sh <out-dir>
#
# Needs Rust 1.89 or later with the wasm32-unknown-unknown target, a clang that can target wasm32
# (set CC_wasm32_unknown_unknown to choose one), wasm-opt, and a wasm-bindgen
# CLI of the same version as the crate in Cargo.lock (set WASM_BINDGEN to
# choose one).
set -euo pipefail

out="${1:?usage: build-inspect-wasm.sh <out-dir>}"
mkdir -p "$out"
out="$(cd "$out" && pwd)"
cd "$(dirname "$0")/.."

# The rest of the workspace is pinned to Rust 1.88. That version passes C structs
# to wasm in a non-standard way, so the parsers would crash at run time.
export RUSTUP_TOOLCHAIN="${WASM_RUST_TOOLCHAIN:-1.97.1}"

bindgen="${WASM_BINDGEN:-wasm-bindgen}"
want="$(awk '/^name = "wasm-bindgen"$/ { getline; gsub(/[^0-9.]/, ""); print }' Cargo.lock)"
have="$("$bindgen" --version | awk '{ print $2 }')"
if [[ "$want" != "$have" ]]; then
  echo "wasm-bindgen CLI is $have, but Cargo.lock has $want." >&2
  echo "Install it: cargo install wasm-bindgen-cli --version $want --locked" >&2
  exit 1
fi

# The language parsers are C. The tree-sitter-language crate ships the few
# standard headers they need. NDEBUG drops its assert helper, which would
# otherwise be defined once per parser. TREE_SITTER_REUSE_ALLOCATOR sends the
# parsers' memory requests to Rust's allocator (see c_alloc.rs).
headers="$(cargo metadata --locked --format-version 1 --filter-platform wasm32-unknown-unknown |
  python3 -c 'import json, os, sys
for package in json.load(sys.stdin)["packages"]:
    if package["name"] == "tree-sitter-language":
        print(os.path.join(os.path.dirname(package["manifest_path"]), "wasm", "include"))')"
export CFLAGS_wasm32_unknown_unknown="-DNDEBUG -DTREE_SITTER_REUSE_ALLOCATOR -I$headers ${CFLAGS_wasm32_unknown_unknown:-}"

# Panic messages name source files. Keep the home folder of whoever builds this
# out of a file that is published.
export CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS="--remap-path-prefix=$PWD=/src --remap-path-prefix=$HOME=/home"

cargo build --locked -p tt-inspect-wasm --target wasm32-unknown-unknown --profile wasm-release
target="${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/wasm-release"
"$bindgen" --target web --out-dir "$out" "$target/tt_inspect_wasm.wasm"
wasm-opt -Oz --enable-bulk-memory --enable-sign-ext --enable-nontrapping-float-to-int \
  --enable-mutable-globals --enable-reference-types --enable-multivalue \
  -o "$out/tt_inspect_wasm_bg.wasm" "$out/tt_inspect_wasm_bg.wasm"
if grep -aqF "$HOME" "$out/tt_inspect_wasm_bg.wasm"; then
  echo "The build contains paths from $HOME." >&2
  exit 1
fi
ls -l "$out"
