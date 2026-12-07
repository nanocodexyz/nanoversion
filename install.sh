#!/bin/sh
set -eu

NV_REPO="${NV_REPO:-nanocodexyz/nanoversion}"
NV_INSTALL_DIR="${NV_INSTALL_DIR:-$HOME/.local/bin}"
NV_VERSION="${NV_VERSION:-latest}"

os_raw="$(uname -s)"
case "$os_raw" in
  Darwin) os="apple-darwin" ;;
  Linux) os="unknown-linux-gnu" ;;
  *)
    printf 'nv installer: unsupported OS: %s\n' "$os_raw" >&2
    exit 1
    ;;
esac

arch_raw="$(uname -m)"
case "$arch_raw" in
  arm64|aarch64) arch="aarch64" ;;
  x86_64|amd64) arch="x86_64" ;;
  *)
    printf 'nv installer: unsupported architecture: %s\n' "$arch_raw" >&2
    exit 1
    ;;
esac

target="${arch}-${os}"
archive="nanoversion-${target}.tar.gz"

if [ "$NV_VERSION" = "latest" ]; then
  base_url="https://github.com/${NV_REPO}/releases/latest/download"
else
  case "$NV_VERSION" in
    v*) tag="$NV_VERSION" ;;
    *) tag="v$NV_VERSION" ;;
  esac
  base_url="https://github.com/${NV_REPO}/releases/download/${tag}"
fi

fetch() {
  url="$1"
  dest="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$url" -o "$dest"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "$dest" "$url"
  else
    printf 'nv installer: curl or wget is required\n' >&2
    exit 1
  fi
}

sha256_file() {
  file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{ print $1 }'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{ print $1 }'
  elif command -v openssl >/dev/null 2>&1; then
    openssl dgst -sha256 "$file" | awk '{ print $NF }'
  else
    printf 'nv installer: sha256sum, shasum, or openssl is required for checksum verification\n' >&2
    exit 1
  fi
}

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM

printf 'Downloading %s (%s)...\n' "$archive" "$NV_VERSION"
fetch "${base_url}/${archive}" "${tmp}/${archive}"
fetch "${base_url}/SHA256SUMS.txt" "${tmp}/SHA256SUMS.txt"

expected="$(awk -v f="$archive" '$2 == f || $2 == ("*" f) { print $1; exit }' "${tmp}/SHA256SUMS.txt")"
if [ -z "$expected" ]; then
  printf 'nv installer: checksum entry for %s not found in SHA256SUMS.txt\n' "$archive" >&2
  exit 1
fi

actual="$(sha256_file "${tmp}/${archive}")"
if [ "$actual" != "$expected" ]; then
  printf 'nv installer: checksum mismatch for %s\n  expected: %s\n  actual:   %s\n' "$archive" "$expected" "$actual" >&2
  exit 1
fi

mkdir -p "${tmp}/extract"
tar -xzf "${tmp}/${archive}" -C "${tmp}/extract"

mkdir -p "$NV_INSTALL_DIR"
for bin in nv nv-server; do
  if [ ! -f "${tmp}/extract/${bin}" ]; then
    printf 'nv installer: expected binary %s missing from archive\n' "$bin" >&2
    exit 1
  fi
  cp "${tmp}/extract/${bin}" "${NV_INSTALL_DIR}/.${bin}.tmp.$$"
  chmod 755 "${NV_INSTALL_DIR}/.${bin}.tmp.$$"
  mv -f "${NV_INSTALL_DIR}/.${bin}.tmp.$$" "${NV_INSTALL_DIR}/${bin}"
done

printf 'Installed nv and nv-server to %s\n' "$NV_INSTALL_DIR"
if "${NV_INSTALL_DIR}/nv" --version >/dev/null 2>&1; then
  "${NV_INSTALL_DIR}/nv" --version
else
  "${NV_INSTALL_DIR}/nv" --help 2>&1 | head -n 5 || true
fi

case ":${PATH:-}:" in
  *":${NV_INSTALL_DIR}:"*) ;;
  *)
    printf '\nAdd %s to your PATH:\n  export PATH="%s:$PATH"\n' "$NV_INSTALL_DIR" "$NV_INSTALL_DIR"
    ;;
esac
