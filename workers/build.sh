#!/usr/bin/env sh
set -eu
cd "$(dirname "$0")/.."
CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_RELEASE_STRIP=true cargo build -q --release --target wasm32-unknown-unknown -p nanoversion-wasm
mkdir -p workers/build
cp target/wasm32-unknown-unknown/release/nanoversion_wasm.wasm workers/build/nanoversion.wasm
