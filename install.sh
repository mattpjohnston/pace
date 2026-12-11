#!/bin/sh
set -eu

REPO="mattpjohnston/pace"
INSTALL_DIR="${PACE_INSTALL_DIR:-${HOME}/.local/bin}"

require_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    printf 'error: required command `%s` was not found in PATH\n' "$1" >&2
    exit 1
  fi
}

require_cmd curl
require_cmd tar
require_cmd awk
require_cmd mktemp

os="$(uname -s)"
arch="$(uname -m)"

case "${os}/${arch}" in
  Linux/x86_64|Linux/amd64)
    target="x86_64-unknown-linux-gnu"
    ;;
  Darwin/arm64|Darwin/aarch64)
    target="aarch64-apple-darwin"
    ;;
  Darwin/x86_64)
    target="x86_64-apple-darwin"
    ;;
  *)
    printf 'error: unsupported platform %s/%s; download a release archive from https://github.com/%s/releases\n' "$os" "$arch" "$REPO" >&2
    exit 1
    ;;
esac

if [ -n "${PACE_VERSION:-}" ]; then
  tag="$PACE_VERSION"
  case "$tag" in
    v*) ;;
    V*) tag="v${tag#V}" ;;
    *) tag="v${tag}" ;;
  esac
else
  effective_url="$(curl --proto '=https' --tlsv1.2 --globoff -fsSLI -o /dev/null -w '%{url_effective}' -- "https://github.com/${REPO}/releases/latest")"
  effective_url="${effective_url%/}"
  tag="${effective_url##*/}"
  if [ -z "$tag" ] || [ "$tag" = "latest" ]; then
    printf 'error: failed to resolve latest release tag from GitHub\n' >&2
    exit 1
  fi
fi

if ! TAG_CHECK="$tag" awk 'BEGIN { exit !(ENVIRON["TAG_CHECK"] ~ /^v[0-9]+\.[0-9]+\.[0-9]+$/) }'; then
  printf 'error: invalid release tag `%s` (expected vX.Y.Z)\n' "$tag" >&2
  exit 1
fi

archive="pace-${tag}-${target}.tar.gz"
base_url="https://github.com/${REPO}/releases/download/${tag}"

tmpdir="$(mktemp -d)"
staged=""
trap 'rm -rf "$tmpdir"; [ -n "${staged:-}" ] && rm -f "$staged"' EXIT INT TERM

printf 'Downloading %s (%s)...\n' "$archive" "$tag"
curl --proto '=https' --tlsv1.2 --globoff -fsSL -o "${tmpdir}/${archive}" -- "${base_url}/${archive}"
curl --proto '=https' --tlsv1.2 --globoff -fsSL -o "${tmpdir}/SHA256SUMS.txt" -- "${base_url}/SHA256SUMS.txt"

expected="$(awk -v file="$archive" '{ gsub(/\r$/, ""); sub(/^\*/, "", $2); if ($2 == file) { print tolower($1); exit } }' "${tmpdir}/SHA256SUMS.txt")"
if [ -z "$expected" ]; then
  printf 'error: %s missing from SHA256SUMS.txt\n' "$archive" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  actual="$(sha256sum "${tmpdir}/${archive}" | awk '{print tolower($1)}')"
elif command -v shasum >/dev/null 2>&1; then
  actual="$(shasum -a 256 "${tmpdir}/${archive}" | awk '{print tolower($1)}')"
else
  printf 'error: neither sha256sum nor shasum found to verify download checksum\n' >&2
  exit 1
fi

if [ "$actual" != "$expected" ]; then
  printf 'error: SHA-256 mismatch for %s\n  expected: %s\n  actual:   %s\n' "$archive" "$expected" "$actual" >&2
  exit 1
fi

tar -xzf "${tmpdir}/${archive}" -C "$tmpdir"
if [ -L "${tmpdir}/pace" ] || [ ! -f "${tmpdir}/pace" ]; then
  printf 'error: extracted archive did not contain regular `pace` binary\n' >&2
  exit 1
fi

mkdir -p "$INSTALL_DIR"
staged="$(mktemp "${INSTALL_DIR}/.pace.tmp.XXXXXX")"
cp "${tmpdir}/pace" "$staged"
chmod 755 "$staged"
mv -f "$staged" "${INSTALL_DIR}/pace"
staged=""

installed_ver="$("${INSTALL_DIR}/pace" --version)"
printf 'Installed %s to %s/pace\n' "$installed_ver" "$INSTALL_DIR"

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    printf '\nAdd %s to your PATH, for example:\n  export PATH="%s:$PATH"\n' "$INSTALL_DIR" "$INSTALL_DIR"
    ;;
esac

printf 'Run `%s/pace setup` to inspect detected providers or wire Claude Code / bar integrations.\n' "$INSTALL_DIR"
