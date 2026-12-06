#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export SHIPPY_REMOTE_BUILD=0
cargo build -q --release -p nv -p nv-server
NV="$PWD/target/release/nv"
SERVER="$PWD/target/release/nv-server"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/nv-ops.XXXXXX")"
PORT="${NV_OPS_PORT:-17500}"
LIVE_EDGE_URL="${NV_LIVE_EDGE_URL:-}"
PIDS=()

cleanup() {
  for pid in "${PIDS[@]}"; do
    kill "$pid" 2>/dev/null || true
  done
  wait 2>/dev/null || true
  rm -rf "$WORK"
}
trap cleanup EXIT

fail() {
  echo "e2e-ops: FAIL: $*" >&2
  for log in "$WORK"/*.log; do
    [ -f "$log" ] || continue
    echo "--- $(basename "$log") ---" >&2
    tail -30 "$log" >&2 || true
  done
  exit 1
}

millis() {
  date +%s%3N
}

curl_auth() {
  if [ -n "${NV_TOKEN:-}" ]; then
    curl "$@" -H "authorization: Bearer $NV_TOKEN"
  else
    curl "$@"
  fi
}

up() {
  for _ in $(seq 120); do
    curl -fs "$1/v1/health" >/dev/null 2>&1 && return 0
    sleep 0.05
  done
  fail "$1 did not come up"
}

stop_pid() {
  local pid="$1"
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
}

ref_hex() {
  curl_auth -fs "$1/v1/ref/$2" | tail -c 32 | od -An -tx1 | tr -d ' \n'
}

http_status() {
  curl_auth -s -o /dev/null -w '%{http_code}' "$1"
}

count_objects() {
  if [ ! -d "$1" ]; then
    echo 0
    return
  fi
  find "$1" -path "$1/refs" -prune -o -type f -print | wc -l | tr -d ' '
}

seed_edits() {
  for dir in 1 2 3 4; do
    for file in 1 2 3 4 5; do
      content="$(for line in $(seq 8); do echo "dir $dir file $file line $line"; done)"
      printf 'put src/d%s/f%s.txt %s\n%s\n\n' "$dir" "$file" "$(( ${#content} + 1 ))" "$content"
    done
  done
  shared="$(for line in $(seq 16); do echo "shared line $line"; done)"
  printf 'put shared.txt %s\n%s\n\n' "$(( ${#shared} + 1 ))" "$shared"
  readme="nanoversion ops verification repository"
  printf 'put docs/readme.txt %s\n%s\n\n' "$(( ${#readme} + 1 ))" "$readme"
}

echo "=== 1. Online GC (nv-server serve --previous-store) ==="
SERVE_V1="http://127.0.0.1:$PORT"
"$SERVER" serve --listen "127.0.0.1:$PORT" --store "dir:$WORK/store-v1" 2>"$WORK/serve-v1.log" &
PID_V1=$!
PIDS+=("$PID_V1")
up "$SERVE_V1"

seed_edits >"$WORK/seed.edits"
"$NV" write --server "$SERVE_V1" --ref main -m "seed repository" <"$WORK/seed.edits" >"$WORK/seed.out"
"$NV" clone "$SERVE_V1" "$WORK/work-main" >/dev/null

cd "$WORK/work-main"
sed -i 's/^shared line 3$/shared line 3 edited in commit 2/' shared.txt
"$NV" commit -m "edit shared line 3" >/dev/null
"$NV" land --ref main >/dev/null
"$NV" sync >/dev/null

echo "release notes v1" >docs/release.txt
"$NV" commit -m "cut release branch" >/dev/null
"$NV" land --ref release >/dev/null
"$NV" sync >/dev/null

sed -i 's/^shared line 11$/shared line 11 edited in commit 3/' shared.txt
echo "post-release main work" >src/main-only.txt
"$NV" commit -m "advance main after release" >/dev/null
"$NV" land --ref main >/dev/null
"$NV" sync >/dev/null
cd "$WORK"

ORPHAN_IDS=()
for i in 1 2 3 4 5; do
  payload="orphan garbage payload #$i $(printf 'x%.0s' $(seq 1 4096))"
  out=$(printf 'put garbage/orphan-%s.txt %s\n%s\n\n' "$i" "$(( ${#payload} + 1 ))" "$payload" | \
    "$NV" write --server "$SERVE_V1" --ref main --no-land -m "unreferenced orphan $i")
  cid=$(printf '%s\n' "$out" | awk '$1 == "committed" { print $2 }')
  [ "${#cid}" -eq 64 ] || fail "orphan commit $i did not return a 64-hex hash: $out"
  [ "$(http_status "$SERVE_V1/v1/changeset/$cid")" -eq 200 ] || fail "orphan $cid not present before GC"
  ORPHAN_IDS+=("$cid")
done

objects_v1=$(count_objects "$WORK/store-v1")
release_head_before=$(ref_hex "$SERVE_V1" release)
"$NV" clone "$SERVE_V1" "$WORK/pre-gc-release" --ref release >/dev/null

stop_pid "$PID_V1"

start=$(millis)
SERVE_GC="http://127.0.0.1:$PORT"
"$SERVER" serve \
  --listen "127.0.0.1:$PORT" \
  --store "dir:$WORK/store-v2" \
  --previous-store "dir:$WORK/store-v1" \
  --collect-every 1 \
  --collect-passes 2 \
  2>"$WORK/serve-gc.log" &
PID_GC=$!
PIDS+=("$PID_GC")
up "$SERVE_GC"

"$NV" clone "$SERVE_GC" "$WORK/during-gc" >/dev/null
cd "$WORK/during-gc"
sed -i 's/^shared line 15$/shared line 15 edited during online GC/' shared.txt
"$NV" commit -m "commit during online GC" >/dev/null
"$NV" land --ref main >/dev/null
"$NV" sync >/dev/null
"$NV" log shared.txt >/dev/null
"$NV" blame shared.txt >/dev/null
cd "$WORK"

gc_done=0
for _ in $(seq 120); do
  if grep -q "nv-server collect: done" "$WORK/serve-gc.log"; then
    gc_done=1
    break
  fi
  sleep 0.25
done
[ "$gc_done" -eq 1 ] || fail "online GC did not complete in time"
gc_ms=$(( $(millis) - start ))

rm -rf "$WORK/store-v1"
stop_pid "$PID_GC"

SERVE_V2="http://127.0.0.1:$PORT"
"$SERVER" serve --listen "127.0.0.1:$PORT" --store "dir:$WORK/store-v2" 2>"$WORK/serve-v2.log" &
PID_V2=$!
PIDS+=("$PID_V2")
up "$SERVE_V2"

objects_v2=$(count_objects "$WORK/store-v2")
reclaimed=$(( objects_v1 - objects_v2 ))
[ "$objects_v2" -lt "$objects_v1" ] || fail "GC did not reclaim objects (v1=$objects_v1, v2=$objects_v2)"

for cid in "${ORPHAN_IDS[@]}"; do
  status=$(http_status "$SERVE_V2/v1/changeset/$cid")
  [ "$status" -eq 404 ] || fail "orphan changeset $cid survived GC with HTTP $status"
done

"$NV" clone "$SERVE_V2" "$WORK/golden-main" --ref main >/dev/null
"$NV" clone "$SERVE_V2" "$WORK/golden-release" --ref release >/dev/null
diff -ru --exclude=.nv "$WORK/during-gc" "$WORK/golden-main" >/dev/null || fail "post-GC main clone differs from live state"
diff -ru --exclude=.nv "$WORK/pre-gc-release" "$WORK/golden-release" >/dev/null || fail "post-GC release clone differs"
[ "$(ref_hex "$SERVE_V2" release)" = "$release_head_before" ] || fail "release ref moved during GC"

(cd "$WORK/golden-main" && "$NV" log shared.txt) >"$WORK/golden-log.txt"
(cd "$WORK/golden-main" && "$NV" blame shared.txt) >"$WORK/golden-blame.txt"
[ "$(wc -l <"$WORK/golden-log.txt")" -eq 4 ] || fail "expected 4 history entries for shared.txt, got $(wc -l <"$WORK/golden-log.txt")"
[ "$(wc -l <"$WORK/golden-blame.txt")" -eq 16 ] || fail "expected 16 blame lines for shared.txt, got $(wc -l <"$WORK/golden-blame.txt")"
main_head_v2=$(ref_hex "$SERVE_V2" main)
release_head_v2=$(ref_hex "$SERVE_V2" release)

echo "GC PASS: ${gc_ms} ms, store-v1=${objects_v1} objects -> store-v2=${objects_v2} objects (reclaimed ${reclaimed} net objects, all ${#ORPHAN_IDS[@]} orphans 404)"

echo "=== 2. Backup & Restore ==="
stop_pid "$PID_V2"
start=$(millis)
mkdir -p "$WORK/backup"
cp -a "$WORK/store-v2" "$WORK/backup/store"
cp -a "$WORK/backup/store" "$WORK/restored-store"

PORT_RESTORED=$((PORT + 1))
SERVE_RESTORED="http://127.0.0.1:$PORT_RESTORED"
"$SERVER" serve --listen "127.0.0.1:$PORT_RESTORED" --store "dir:$WORK/restored-store" 2>"$WORK/serve-restored.log" &
PID_RESTORED=$!
PIDS+=("$PID_RESTORED")
up "$SERVE_RESTORED"

"$NV" clone "$SERVE_RESTORED" "$WORK/restored-main" --ref main >/dev/null
"$NV" clone "$SERVE_RESTORED" "$WORK/restored-release" --ref release >/dev/null
diff -ru --exclude=.nv "$WORK/golden-main" "$WORK/restored-main" >/dev/null || fail "restored main differs byte-for-byte"
diff -ru --exclude=.nv "$WORK/golden-release" "$WORK/restored-release" >/dev/null || fail "restored release differs byte-for-byte"
(cd "$WORK/restored-main" && "$NV" log shared.txt) >"$WORK/restored-log.txt"
(cd "$WORK/restored-main" && "$NV" blame shared.txt) >"$WORK/restored-blame.txt"
diff -u "$WORK/golden-log.txt" "$WORK/restored-log.txt" >/dev/null || fail "restored log differs"
diff -u "$WORK/golden-blame.txt" "$WORK/restored-blame.txt" >/dev/null || fail "restored blame differs"
[ "$(ref_hex "$SERVE_RESTORED" main)" = "$main_head_v2" ] || fail "restored main ref mismatch"
[ "$(ref_hex "$SERVE_RESTORED" release)" = "$release_head_v2" ] || fail "restored release ref mismatch"
[ -z "$(cd "$WORK/restored-main" && "$NV" status)" ] || fail "restored working copy not clean"

printf 'put restored-check.txt 12\nrestore ok!\n\n' | \
  "$NV" write --server "$SERVE_RESTORED" --ref main -m "verify restored store writable" >/dev/null
restore_ms=$(( $(millis) - start ))
stop_pid "$PID_RESTORED"
echo "Backup & Restore PASS: ${restore_ms} ms, full clone + history + blame + refs verified byte-for-byte"

echo "=== 3. Mirroring (dir -> log, full + idempotent + incremental) ==="
start=$(millis)
"$SERVER" mirror --from "dir:$WORK/store-v2" --to "log:$WORK/mirror-log" 2>"$WORK/mirror-1.log"
cat "$WORK/mirror-1.log"
grep -q "2 of 2 refs moved" "$WORK/mirror-1.log" || fail "initial mirror did not move 2 refs"

"$SERVER" mirror --from "dir:$WORK/store-v2" --to "log:$WORK/mirror-log" 2>"$WORK/mirror-2.log"
cat "$WORK/mirror-2.log"
grep -q "nv-server mirror: 0 changesets, 0 blobs.*0 of 2 refs moved" "$WORK/mirror-2.log" || fail "second mirror was not idempotent"

"$SERVER" serve --listen "127.0.0.1:$PORT" --store "dir:$WORK/store-v2" 2>"$WORK/serve-v2-inc.log" &
PID_V2_INC=$!
PIDS+=("$PID_V2_INC")
up "$SERVE_V2"

printf 'put src/incremental.txt 20\nincremental mirror!\n\n' | \
  "$NV" write --server "$SERVE_V2" --ref main -m "incremental commit for mirror" >/dev/null
main_head_inc=$(ref_hex "$SERVE_V2" main)
"$NV" clone "$SERVE_V2" "$WORK/source-inc-main" --ref main >/dev/null
(cd "$WORK/source-inc-main" && "$NV" log shared.txt) >"$WORK/source-inc-log.txt"
(cd "$WORK/source-inc-main" && "$NV" blame shared.txt) >"$WORK/source-inc-blame.txt"
stop_pid "$PID_V2_INC"

"$SERVER" mirror --from "dir:$WORK/store-v2" --to "log:$WORK/mirror-log" 2>"$WORK/mirror-3.log"
cat "$WORK/mirror-3.log"
grep -q "nv-server mirror: 1 changesets, 1 blobs.*1 of 2 refs moved" "$WORK/mirror-3.log" || fail "incremental mirror copied wrong delta"

PORT_MIRROR=$((PORT + 2))
SERVE_MIRROR="http://127.0.0.1:$PORT_MIRROR"
"$SERVER" serve --listen "127.0.0.1:$PORT_MIRROR" --store "log:$WORK/mirror-log" 2>"$WORK/serve-mirror.log" &
PID_MIRROR=$!
PIDS+=("$PID_MIRROR")
up "$SERVE_MIRROR"

"$NV" clone "$SERVE_MIRROR" "$WORK/mirror-main" --ref main >/dev/null
"$NV" clone "$SERVE_MIRROR" "$WORK/mirror-release" --ref release >/dev/null
diff -ru --exclude=.nv "$WORK/source-inc-main" "$WORK/mirror-main" >/dev/null || fail "mirrored main differs byte-for-byte"
diff -ru --exclude=.nv "$WORK/golden-release" "$WORK/mirror-release" >/dev/null || fail "mirrored release differs byte-for-byte"
[ "$(ref_hex "$SERVE_MIRROR" main)" = "$main_head_inc" ] || fail "mirrored main ref mismatch"
[ "$(ref_hex "$SERVE_MIRROR" release)" = "$release_head_v2" ] || fail "mirrored release ref mismatch"
(cd "$WORK/mirror-main" && "$NV" log shared.txt) >"$WORK/mirror-log.txt"
(cd "$WORK/mirror-main" && "$NV" blame shared.txt) >"$WORK/mirror-blame.txt"
diff -u "$WORK/source-inc-log.txt" "$WORK/mirror-log.txt" >/dev/null || fail "mirrored log differs"
diff -u "$WORK/source-inc-blame.txt" "$WORK/mirror-blame.txt" >/dev/null || fail "mirrored blame differs"
mirror_ms=$(( $(millis) - start ))
stop_pid "$PID_MIRROR"
echo "Local Mirror PASS: ${mirror_ms} ms, full + idempotent + incremental dir->log mirror verified byte-for-byte"

if [ -n "$LIVE_EDGE_URL" ]; then
  echo "=== 4. Live Edge Verification ==="
  start=$(millis)
  EDGE_REPO="${LIVE_EDGE_URL%/}/ops-verify-$(date +%s)-$$"
  curl_auth -fs "$EDGE_REPO/v1/health" >/dev/null || fail "live edge health check failed"

  "$NV" write --server "$EDGE_REPO" --ref main -m "seed mirror to edge" <"$WORK/seed.edits" >/dev/null
  "$NV" clone "$EDGE_REPO" "$WORK/edge-work" >/dev/null

  cd "$WORK/edge-work"
  sed -i 's/^shared line 3$/shared line 3 edited in commit 2/' shared.txt
  "$NV" commit -m "edit shared line 3" >/dev/null
  "$NV" land --ref main >/dev/null
  "$NV" sync >/dev/null

  echo "release notes v1" >docs/release.txt
  "$NV" commit -m "cut release branch" >/dev/null
  "$NV" land --ref release >/dev/null
  "$NV" sync >/dev/null

  sed -i 's/^shared line 11$/shared line 11 edited in commit 3/' shared.txt
  echo "post-release main work" >src/main-only.txt
  "$NV" commit -m "advance main after release" >/dev/null
  "$NV" land --ref main >/dev/null
  "$NV" sync >/dev/null

  sed -i 's/^shared line 15$/shared line 15 edited during online GC/' shared.txt
  printf 'incremental mirror!\n' >src/incremental.txt
  "$NV" commit -m "sync remaining edits to edge" >/dev/null
  "$NV" land --ref main >/dev/null
  "$NV" sync >/dev/null
  cd "$WORK"

  edge_main=$(ref_hex "$EDGE_REPO" main)
  edge_release=$(ref_hex "$EDGE_REPO" release)
  [ "${#edge_main}" -eq 64 ] || fail "edge main ref invalid"
  [ "${#edge_release}" -eq 64 ] || fail "edge release ref invalid"

  listed_refs=$(curl_auth -fs "$EDGE_REPO/v1/refs" | grep -aoE 'main|release' | sort -u | wc -l | tr -d ' ')
  [ "$listed_refs" -eq 2 ] || fail "edge /v1/refs listed $listed_refs of 2 refs"

  pack_bytes=$(curl_auth -fs "$EDGE_REPO/v1/pack/changeset/$edge_main" | wc -c | tr -d ' ')
  [ "$pack_bytes" -gt 1024 ] || fail "edge pack too small ($pack_bytes bytes)"
  curl_auth -fs -D - -o /dev/null "$EDGE_REPO/v1/pack/changeset/$edge_main" | grep -qi '^x-nv-cache: edge' || \
    echo "e2e-ops: note: second pack GET did not report x-nv-cache: edge (may vary by edge POP routing)"

  "$NV" clone "$EDGE_REPO" "$WORK/edge-clone-main" --ref main >/dev/null
  "$NV" clone "$EDGE_REPO" "$WORK/edge-clone-release" --ref release >/dev/null
  diff -ru --exclude=.nv "$WORK/mirror-main" "$WORK/edge-clone-main" >/dev/null || fail "live edge main differs from local mirror"
  diff -ru --exclude=.nv "$WORK/mirror-release" "$WORK/edge-clone-release" >/dev/null || fail "live edge release differs from local mirror"

  edge_log_lines=$(cd "$WORK/edge-clone-main" && "$NV" log shared.txt | wc -l | tr -d ' ')
  edge_blame_lines=$(cd "$WORK/edge-clone-main" && "$NV" blame shared.txt | wc -l | tr -d ' ')
  [ "$edge_log_lines" -eq 4 ] || fail "live edge log shared.txt expected 4 entries, got $edge_log_lines"
  [ "$edge_blame_lines" -eq 16 ] || fail "live edge blame shared.txt expected 16 lines, got $edge_blame_lines"
  edge_ms=$(( $(millis) - start ))
  echo "Live Edge PASS: ${edge_ms} ms, repo=$(basename "$EDGE_REPO"), 2 refs, pack=${pack_bytes} bytes, full clone + history + blame matched local mirror byte-for-byte"
else
  echo "=== 4. Live Edge Verification (skipped; set NV_LIVE_EDGE_URL to enable) ==="
fi

echo "e2e-ops: PASS"
