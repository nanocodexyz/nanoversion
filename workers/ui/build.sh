#!/usr/bin/env sh
set -eu
cd "$(dirname "$0")"
[ -d node_modules ] || bun install --no-summary >/dev/null
bun build.mjs
