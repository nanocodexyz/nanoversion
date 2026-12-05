#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export SHIPPY_REMOTE_BUILD=0
cargo build -q --release -p nv -p nv-server
NV="$PWD/target/release/nv"
SERVER="$PWD/target/release/nv-server"
WORK="$(mktemp -d)"
PORT="${NV_E2E_PORT:-17400}"
SERVE="http://127.0.0.1:$PORT"
CACHE="http://127.0.0.1:$((PORT + 1))"
DAEMON="http://127.0.0.1:$((PORT + 2))"
DIRS="${NV_E2E_DIRS:-8}"
FILES="${NV_E2E_FILES:-25}"
PIDS=()
cleanup() {
  kill "${PIDS[@]}" 2>/dev/null || true
  rm -rf "$WORK"
}
trap cleanup EXIT
fail() {
  echo "e2e: FAIL: $*" >&2
  exit 1
}
up() {
  for _ in $(seq 100); do
    curl -fs "$1/v1/health" >/dev/null 2>&1 && return 0
    sleep 0.05
  done
  fail "$1 did not come up"
}
stat_of() {
  curl -fs "$1/v1/stats" | awk -v key="$2" '$1 == key { print $2 }'
}
millis() {
  date +%s%3N
}

"$SERVER" serve --listen "127.0.0.1:$PORT" --store "dir:$WORK/store" 2>"$WORK/serve.log" &
PIDS+=($!)
up "$SERVE"
"$SERVER" cache --listen "127.0.0.1:$((PORT + 1))" --upstream "$SERVE" --bytes-max 67108864 2>"$WORK/cache.log" &
PIDS+=($!)
"$SERVER" daemon --listen "127.0.0.1:$((PORT + 2))" --upstream "$CACHE" --dir "$WORK/daemon" --bytes-max 67108864 2>"$WORK/daemon.log" &
PIDS+=($!)
up "$CACHE"
up "$DAEMON"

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
"$NV" write --server "$SERVE" --ref main -m "seed" <"$WORK/seed.edits" >"$WORK/seed.out"
echo "seeded $((DIRS * FILES + 1)) files: $(tail -1 "$WORK/seed.out")"

start=$(millis)
"$NV" clone "$SERVE" "$WORK/a" --objects "$DAEMON" | tee "$WORK/clone-a.out"
echo "full clone a: $(( $(millis) - start )) ms"
start=$(millis)
"$NV" clone "$SERVE" "$WORK/b" --objects "$DAEMON" | tee "$WORK/clone-b.out"
echo "full clone b (warm tiers): $(( $(millis) - start )) ms"
[ "$(find "$WORK/a" -path "$WORK/a/.nv" -prune -o -type f -print | wc -l)" -eq $((DIRS * FILES + 1)) ] || fail "clone a file count"
start=$(millis)
[ -z "$(cd "$WORK/a" && "$NV" status)" ] || fail "fresh clone a is not clean"
echo "status of a clean $((DIRS * FILES + 1))-file copy: $(( $(millis) - start )) ms"

cd "$WORK/a"
echo "a edit" >>src/d1/f1.txt
sed -i 's/^shared line 2$/shared line 2 edited by a/' shared.txt
[ "$("$NV" status | wc -l)" -eq 2 ] || fail "status a"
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
echo "concurrent lands: $(( $(millis) - start )) ms"
cat "$WORK/land-a.out" "$WORK/land-b.out"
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
diff <(cd "$WORK/a" && "$NV" cat main shared.txt) "$WORK/b/shared.txt" >/dev/null || fail "server shared differs from b"
echo "different files and same file, different lines: merged on the server, both copies identical"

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
echo "same line: $(head -1 "$WORK/conflict.out" | sed 's/^nv: //') $(sed -n 2p "$WORK/conflict.out" | tr -d ' ')"

(cd "$WORK/a" && "$NV" log shared.txt | wc -l | xargs echo "history of shared.txt: changesets")
(cd "$WORK/a" && "$NV" blame shared.txt | grep -c "" | xargs echo "blame lines of shared.txt:")

served_before=$(stat_of "$DAEMON" served_objects)
start=$(millis)
"$NV" clone "$SERVE" "$WORK/sparse" --objects "$DAEMON" --sparse src/d3 | tee "$WORK/clone-sparse.out"
echo "sparse clone: $(( $(millis) - start )) ms"
served_after=$(stat_of "$DAEMON" served_objects)
sparse_files=$(find "$WORK/sparse" -path "$WORK/sparse/.nv" -prune -o -type f -print | wc -l)
[ "$sparse_files" -eq "$FILES" ] || fail "sparse clone has $sparse_files files, wanted $FILES"
[ -z "$(find "$WORK/sparse" -path "$WORK/sparse/.nv" -prune -o -type f -print | grep -v "/src/d3/")" ] || fail "sparse clone has files outside src/d3"
expected=$((3 + FILES))
served=$((served_after - served_before))
[ "$served" -eq "$expected" ] || fail "sparse clone fetched $served objects through the daemon, wanted $expected (3 trees + $FILES blobs)"
echo "sparse clone of src/d3: $sparse_files files, daemon served $served objects (root, src, src/d3 trees + $FILES blobs)"

for tier in "$SERVE" "$CACHE" "$DAEMON"; do
  echo "stats $tier: $(curl -fs "$tier/v1/stats" | tr '\n' ' ')"
done
echo "e2e: PASS"
