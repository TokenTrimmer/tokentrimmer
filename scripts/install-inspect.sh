#!/usr/bin/env sh
# Install the prebuilt standalone `tt-inspect` binary with fail-closed SHA-256
# verification against the release's SHA256SUMS.txt.
#
# Environment overrides:
#   TT_INSPECT_VERSION  Release tag to install (default: inspect-v0.11.0)
#   TT_INSTALL_DIR      Destination directory (default: $HOME/.local/bin)
set -eu

TT_INSPECT_VERSION="${TT_INSPECT_VERSION:-inspect-v0.11.0}"
TT_INSTALL_DIR="${TT_INSTALL_DIR:-${HOME}/.local/bin}"
REPO="tokentrimmer/tokentrimmer"

is_sha256_hex() {
  case "$1" in
    ''|*[!0123456789abcdef]*)
      return 1
      ;;
  esac
  [ "${#1}" -eq 64 ]
}

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256_out="$(sha256sum "$1")"
  elif command -v shasum >/dev/null 2>&1; then
    sha256_out="$(shasum -a 256 "$1")"
  else
    echo "error: neither sha256sum nor shasum is available for SHA-256 verification" >&2
    exit 1
  fi
  printf '%s\n' "$sha256_out" | awk '{print tolower($1)}'
}

detect_archive() {
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}-${arch}" in
    Linux-x86_64|Linux-amd64)
      echo "tt-inspect-linux-x86_64.tar.gz"
      ;;
    Darwin-arm64|Darwin-aarch64)
      echo "tt-inspect-darwin-arm64.tar.gz"
      ;;
    Darwin-x86_64|Darwin-amd64)
      echo "tt-inspect-darwin-x86_64.tar.gz"
      ;;
    *)
      echo "error: unsupported platform '${os}-${arch}' (supported: Linux-x86_64, Darwin-arm64, Darwin-x86_64)" >&2
      exit 1
      ;;
  esac
}

if ! command -v curl >/dev/null 2>&1; then
  echo "error: curl is required to download tt-inspect" >&2
  exit 1
fi

if ! command -v tar >/dev/null 2>&1; then
  echo "error: tar is required to extract tt-inspect" >&2
  exit 1
fi

archive="$(detect_archive)"
base_url="https://github.com/${REPO}/releases/download/${TT_INSPECT_VERSION}"

tmp_dir="$(mktemp -d -t tt-inspect-install.XXXXXX)"
cleanup() {
  rm -rf "$tmp_dir"
}
trap cleanup EXIT

archive_path="${tmp_dir}/${archive}"
sums_path="${tmp_dir}/SHA256SUMS.txt"

echo "Downloading ${archive} (${TT_INSPECT_VERSION})..."
curl --fail --silent --show-error --location --proto '=https' --tlsv1.2 \
  -o "$archive_path" "${base_url}/${archive}"

echo "Downloading SHA256SUMS.txt..."
curl --fail --silent --show-error --location --proto '=https' --tlsv1.2 \
  -o "$sums_path" "${base_url}/SHA256SUMS.txt"

# Fail closed: require an exact entry for this archive with a 64-hex digest.
expected_sha="$(awk -v target="$archive" '
  {
    file = $2
    sub(/^\*/, "", file)
    if (file == target) {
      print tolower($1)
      exit
    }
  }
' "$sums_path")"

if ! is_sha256_hex "$expected_sha"; then
  echo "error: could not find a valid SHA-256 entry for ${archive} in SHA256SUMS.txt" >&2
  exit 1
fi

actual_sha="$(sha256_file "$archive_path")"
if [ "$actual_sha" != "$expected_sha" ]; then
  echo "error: SHA-256 verification failed for ${archive}" >&2
  echo "  expected: ${expected_sha}" >&2
  echo "  actual:   ${actual_sha}" >&2
  exit 1
fi

mkdir -p "$TT_INSTALL_DIR"
tar -xzf "$archive_path" -C "$tmp_dir"
if [ ! -f "${tmp_dir}/tt-inspect" ]; then
  echo "error: archive ${archive} did not contain expected tt-inspect binary" >&2
  exit 1
fi

install_path="${TT_INSTALL_DIR}/tt-inspect"
mv -f "${tmp_dir}/tt-inspect" "$install_path"
chmod +x "$install_path"

installed_version="$("${install_path}" --version)"
echo "Installed ${installed_version} to ${install_path}"
case ":${PATH:-}:" in
  *":${TT_INSTALL_DIR}:"*)
    ;;
  *)
    echo "Hint: add ${TT_INSTALL_DIR} to your PATH:"
    echo "  export PATH=\"${TT_INSTALL_DIR}:\$PATH\""
    ;;
esac
