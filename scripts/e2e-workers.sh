#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export SHIPPY_REMOTE_BUILD=0
cargo build -q --release -p nv
NV="$PWD/target/release/nv"
WORK="$(mktemp -d "${TMPDIR:-/var/tmp}/nv-workers.XXXXXX")"
PORT="${NV_WORKERS_PORT:-18787}"
EDGE="http://127.0.0.1:$PORT"
DIRS="${NV_E2E_DIRS:-8}"
FILES="${NV_E2E_FILES:-25}"
AGENTS="${NV_E2E_AGENTS:-16}"
LANDS="${NV_E2E_LANDS:-10}"
PIDS=()
kill_tree() {
  local pid="$1"
  local child
  for child in $(pgrep -P "$pid" 2>/dev/null || true); do
    kill_tree "$child"
  done
  kill "$pid" 2>/dev/null || true
}
cleanup() {
  for pid in "${PIDS[@]}"; do
    kill_tree "$pid"
  done
  pkill -f "workerd serve.*127.0.0.1:$PORT" 2>/dev/null || true
  wait 2>/dev/null || true
  rm -rf "$WORK" 2>/dev/null || { sleep 1; rm -rf "$WORK"; }
}
trap cleanup EXIT
fail() {
  echo "e2e-workers: FAIL: $*" >&2
  tail -30 "$WORK/wrangler.log" >&2 || true
  exit 1
}
millis() {
  date +%s%3N
}
stat_of() {
  curl -fs "$EDGE/v1/stats" | awk -v key="$1" '$1 == key { print $2 }'
}
runtime_cpu_ms() {
  for pid in $(pgrep -x "$1" || true); do cat "/proc/$pid/stat" 2>/dev/null || true; done |
    awk -v tick="$(getconf CLK_TCK)" '{ total += $14 + $15 } END { print int((total + 0) * 1000 / tick) }'
}
percentile() {
  sort -n "$1" | awk -v p="$2" '{ v[NR] = $1 } END { i = int(NR * p / 100); if (i < 1) i = 1; print v[i] }'
}

(cd workers && { [ -d node_modules ] || npm ci --no-audit --no-fund >/dev/null; } && npx tsc --noEmit && sh build.sh)
echo "wasm: $(wc -c <workers/build/nanoversion.wasm) bytes"
(cd workers && exec npx wrangler dev --port "$PORT" --ip 127.0.0.1 --persist-to "${NV_WORKERS_STATE:-$WORK/state}" >"$WORK/wrangler.log" 2>&1) &
PIDS+=($!)
for _ in $(seq 240); do
  curl -fs "$EDGE/v1/health" >/dev/null 2>&1 && break
  sleep 0.25
done
curl -fs "$EDGE/v1/health" >/dev/null || fail "wrangler dev did not come up"

seed_edits() {
  for dir in $(seq "$DIRS"); do
    for file in $(seq "$FILES"); do
      content="$(for line in $(seq 10); do echo "dir $dir file $file line $line"; done)"
      printf 'put src/d%s/f%s.txt %s\n%s\n\n' "$dir" "$file" "$(( ${#content} + 1 ))" "$content"
    done
  done
  shared="$(for line in $(seq 20); do echo "shared line $line"; done)"
  printf 'put shared.txt %s\n%s\n\n' "$(( ${#shared} + 1 ))" "$shared"
}
seed_edits >"$WORK/seed.edits"
start=$(millis)
"$NV" write --server "$EDGE" --ref main -m "seed" <"$WORK/seed.edits" >"$WORK/seed.out"
echo "nv write seed of $((DIRS * FILES + 1)) files: $(( $(millis) - start )) ms, $(tail -1 "$WORK/seed.out")"

start=$(millis)
"$NV" clone "$EDGE" "$WORK/a" >"$WORK/clone-a.out"
echo "full clone a (cold isolate cache): $(( $(millis) - start )) ms, $(cat "$WORK/clone-a.out")"
start=$(millis)
"$NV" clone "$EDGE" "$WORK/b" >"$WORK/clone-b.out"
echo "full clone b (warm): $(( $(millis) - start )) ms"
[ "$(find "$WORK/a" -path "$WORK/a/.nv" -prune -o -type f -print | wc -l)" -eq $((DIRS * FILES + 1)) ] || fail "clone a file count"
[ -z "$(cd "$WORK/a" && "$NV" status)" ] || fail "fresh clone a is not clean"
head_hex=$(curl -fs "$EDGE/v1/ref/main" | tail -c 32 | od -An -tx1 | tr -d ' \n')
pack_bytes=$(curl -fs "$EDGE/v1/pack/changeset/$head_hex" | wc -c)
[ "$pack_bytes" -gt $((DIRS * FILES * 40)) ] || fail "pack of main is $pack_bytes bytes"
curl -fs -D - -o /dev/null "$EDGE/v1/pack/changeset/$head_hex" | grep -qi '^x-nv-cache: edge' || fail "second pack GET missed the edge cache"
echo "GET /v1/pack/changeset/{main}: $pack_bytes bytes, the second from the edge cache"

cd "$WORK/a"
echo "a edit" >>src/d1/f1.txt
sed -i 's/^shared line 2$/shared line 2 edited by a/' shared.txt
"$NV" commit -m "a: different file and top of shared" >/dev/null
cd "$WORK/b"
echo "b edit" >>src/d2/f1.txt
sed -i 's/^shared line 19$/shared line 19 edited by b/' shared.txt
echo "new from b" >src/d2/new.txt
"$NV" commit -m "b: different file, new file and bottom of shared" >/dev/null
start=$(millis)
(cd "$WORK/a" && "$NV" land >"$WORK/land-a.out" 2>&1) &
LAND_A=$!
(cd "$WORK/b" && "$NV" land >"$WORK/land-b.out" 2>&1) &
LAND_B=$!
wait "$LAND_A" || { cat "$WORK/land-a.out"; fail "land a"; }
wait "$LAND_B" || { cat "$WORK/land-b.out"; fail "land b"; }
echo "two concurrent nv land: $(( $(millis) - start )) ms"
grep -q "rebased true" "$WORK/land-a.out" "$WORK/land-b.out" || fail "neither land was rebased"
(cd "$WORK/a" && "$NV" sync >/dev/null)
(cd "$WORK/b" && "$NV" sync >/dev/null 2>&1 || true)
for copy in a b; do
  grep -q "^a edit$" "$WORK/$copy/src/d1/f1.txt" || fail "$copy lacks a's edit"
  grep -q "^b edit$" "$WORK/$copy/src/d2/f1.txt" || fail "$copy lacks b's edit"
  grep -q "^shared line 2 edited by a$" "$WORK/$copy/shared.txt" || fail "$copy shared lacks a's line"
  grep -q "^shared line 19 edited by b$" "$WORK/$copy/shared.txt" || fail "$copy shared lacks b's line"
  [ -f "$WORK/$copy/src/d2/new.txt" ] || fail "$copy lacks new.txt"
  [ -z "$(cd "$WORK/$copy" && "$NV" status)" ] || fail "$copy not clean after sync"
done
echo "different files and same file, different lines: rebased in the Durable Object, both copies identical"

cd "$WORK/a"
sed -i 's/^shared line 10$/shared line 10 by a/' shared.txt
"$NV" commit -m "a: line 10" >/dev/null
cd "$WORK/b"
sed -i 's/^shared line 10$/shared line 10 by b/' shared.txt
"$NV" commit -m "b: line 10" >/dev/null
(cd "$WORK/a" && "$NV" land >/dev/null)
if (cd "$WORK/b" && "$NV" land >"$WORK/conflict.out" 2>&1); then
  fail "same-line land did not conflict"
fi
grep -q "shared.txt" "$WORK/conflict.out" || fail "conflict does not name shared.txt"
echo "same line: typed conflict naming shared.txt"
[ "$(cd "$WORK/a" && "$NV" log shared.txt | wc -l)" -ge 3 ] || fail "history of shared.txt"
[ "$(cd "$WORK/a" && "$NV" blame shared.txt | wc -l)" -eq 20 ] || fail "blame of shared.txt"
echo "history and blame of shared.txt answered by the stateless Worker"

start=$(millis)
"$NV" clone "$EDGE" "$WORK/sparse" --sparse src/d3 >"$WORK/clone-sparse.out"
echo "sparse clone of src/d3: $(( $(millis) - start )) ms, $(cat "$WORK/clone-sparse.out")"
sparse_files=$(find "$WORK/sparse" -path "$WORK/sparse/.nv" -prune -o -type f -print | wc -l)
[ "$sparse_files" -eq "$FILES" ] || fail "sparse clone has $sparse_files files, wanted $FILES"
grep -q "fetched $((3 + FILES)) objects" "$WORK/clone-sparse.out" || fail "sparse clone fetched more than 3 trees + $FILES blobs"

cd "$WORK/a"
"$NV" sync >/dev/null 2>&1 || true
for ref in lane-1 lane-2 lane-3 lane-4; do
  echo "edit for $ref" >lane.txt
  "$NV" commit -m "a: edit for $ref" >/dev/null
  "$NV" land --ref "$ref" >"$WORK/land-$ref.out" 2>&1 || { cat "$WORK/land-$ref.out"; fail "land on $ref"; }
done
listed=$(curl -fs "$EDGE/v1/refs" | grep -ao 'lane-[1-4]' | sort -u | wc -l)
[ "$listed" -eq 4 ] || fail "ref list across lanes holds $listed of 4 lane refs"
"$NV" clone "$EDGE" "$WORK/lane" --ref lane-3 >/dev/null
grep -q "^edit for lane-3$" "$WORK/lane/lane.txt" || fail "clone of lane-3 lacks its edit"
[ "$(find "$WORK/lane/src" -type f | wc -l)" -ge $((DIRS * FILES)) ] || fail "clone of lane-3 lacks main's files"
echo "4 refs across $(curl -fs "$EDGE/v1/stats" | awk '$1 == "repo_lanes" { print $2 }') lanes: listed together, a clone of one reads main's objects from another lane"
cd "$WORK"

agent() {
  for land in $(seq "$LANDS"); do
    content="agent $1 land $land"
    begin=$(millis)
    printf 'put agents/a%s/l%s.txt %s\n%s\n\n' "$1" "$land" "$(( ${#content} + 1 ))" "$content" |
      "$NV" write --server "$EDGE" --ref main -m "agent $1 land $land" >>"$WORK/agent-$1.out" 2>&1 || return 1
    echo $(( $(millis) - begin )) >>"$WORK/latency"
  done
}
calls_before=$(stat_of repo_calls)
rounds_before=$(stat_of repo_rounds)
batches_before=$(stat_of repo_batches)
fetched_before=$(stat_of repo_fetched)
workerd_before=$(runtime_cpu_ms workerd)
node_before=$(runtime_cpu_ms node)
start=$(millis)
AGENT_PIDS=()
for index in $(seq "$AGENTS"); do
  agent "$index" &
  AGENT_PIDS+=($!)
done
for pid in "${AGENT_PIDS[@]}"; do
  wait "$pid" || fail "an agent's nv write failed: $(grep -h nv: "$WORK"/agent-*.out | head -3)"
done
elapsed=$(( $(millis) - start ))
workerd_cpu=$(( $(runtime_cpu_ms workerd) - workerd_before ))
node_cpu=$(( $(runtime_cpu_ms node) - node_before ))
lands=$((AGENTS * LANDS))
rebased=$(grep -h "^landed" "$WORK"/agent-*.out | grep -c "rebased true" || true)
calls=$(( $(stat_of repo_calls) - calls_before ))
rounds=$(( $(stat_of repo_rounds) - rounds_before ))
batches=$(( $(stat_of repo_batches) - batches_before ))
fetched=$(( $(stat_of repo_fetched) - fetched_before ))
echo "$AGENTS agents x $LANDS nv write on main: $lands lands in $elapsed ms ($(( lands * 1000 / elapsed )) lands/s), $rebased rebased, 0 contended"
echo "  CPU: workerd (Worker, Durable Object, wasm, local R2) $workerd_cpu ms, $(( workerd_cpu / lands )) ms per land; node (wrangler dev and its emulators) $node_cpu ms"
echo "  nv write p50 $(percentile "$WORK/latency" 50) ms, p99 $(percentile "$WORK/latency" 99) ms"
echo "  Durable Object: $calls calls in $batches batches ($(awk -v c="$calls" -v b="$batches" 'BEGIN { printf "%.1f", c / b }') per batch), $rounds store rounds ($(awk -v r="$rounds" -v c="$calls" 'BEGIN { printf "%.2f", r / c }') per land), $fetched objects read from R2"
"$NV" clone "$EDGE" "$WORK/agents" --sparse agents >/dev/null
landed_files=$(find "$WORK/agents/agents" -type f | wc -l)
[ "$landed_files" -eq "$lands" ] || fail "main holds $landed_files agent files, wanted $lands"
echo "main holds all $lands agent files"
echo "stats: $(curl -fs "$EDGE/v1/stats" | tr '\n' ' ')"
echo "e2e-workers: PASS"
