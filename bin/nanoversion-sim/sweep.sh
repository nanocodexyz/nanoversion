#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
SEEDS="${1:-200}"
STEPS="${2:-400}"
JOBS="$(nproc 2>/dev/null || echo 4)"
CHUNK=$(( (SEEDS + JOBS * 4 - 1) / (JOBS * 4) ))
SIM=target/release/nanoversion-sim
export SHIPPY_REMOTE_BUILD=0
cargo build --release --quiet -p nanoversion-sim

run_chunk() {
  local low="$1"
  local high=$(( low + CHUNK ))
  if (( high > SEEDS )); then high="$SEEDS"; fi
  local output
  if ! output="$("$SIM" --seeds "$low..$high" --steps "$STEPS" 2>&1)"; then
    printf '%s\n' "$output" | grep -E '^(violation|replay)' >&2 || printf '%s\n' "$output" | tail -n 20 >&2
    return 1
  fi
}
export -f run_chunk
export SIM SEEDS STEPS CHUNK

if ! seq 0 "$CHUNK" $(( SEEDS - 1 )) | xargs -P "$JOBS" -I{} bash -c 'run_chunk {}'; then
  echo "sim sweep FAILED ($SEEDS seeds x $STEPS steps): run the replay command above" >&2
  exit 1
fi
echo "sim sweep: $SEEDS seeds x $STEPS steps passed, each seed run twice with identical digests"
"$SIM" --canaries
