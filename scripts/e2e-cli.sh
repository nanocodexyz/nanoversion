#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export SHIPPY_REMOTE_BUILD=0
cargo build -q --release -p nv -p nv-server
NV="$PWD/target/release/nv"
SERVER="$PWD/target/release/nv-server"
WORK="$(mktemp -d)"
PORT="${NV_E2E_CLI_PORT:-17450}"
SERVE="http://127.0.0.1:$PORT"
PIDS=()
cleanup() {
  kill "${PIDS[@]}" 2>/dev/null || true
  rm -rf "$WORK"
}
trap cleanup EXIT
fail() {
  echo "e2e-cli: FAIL: $*" >&2
  exit 1
}
assert_eq() {
  if [ "$1" != "$2" ]; then
    fail "$3: got '$1', want '$2'"
  fi
}
json_eval() {
  local expr="$1"
  if command -v bun >/dev/null 2>&1; then
    bun -e "const d = JSON.parse(await Bun.stdin.text()); const v = ($expr); if (v === undefined || v === null) console.log('null'); else if (typeof v === 'object') console.log(JSON.stringify(v)); else console.log(String(v));"
  else
    python3 -c "import json,sys; d=json.load(sys.stdin); print($expr)"
  fi
}
assert_json() {
  local json="$1"
  local expr="$2"
  local want="$3"
  local label="$4"
  local got
  got="$(printf '%s' "$json" | json_eval "$expr")" || fail "$label: invalid JSON: $json"
  assert_eq "$got" "$want" "$label"
}
stat_of() {
  curl -fs "$1/v1/stats" | awk -v key="$2" '$1 == key { print $2 }'
}

"$SERVER" serve --listen "127.0.0.1:$PORT" --store "dir:$WORK/store" 2>"$WORK/serve.log" &
PIDS+=($!)
for _ in $(seq 100); do
  curl -fs "$SERVE/v1/health" >/dev/null 2>&1 && break
  sleep 0.05
done
curl -fs "$SERVE/v1/health" >/dev/null || fail "nv-server did not come up"

echo "1. nv init + .gitignore/.nvignore + .git exclusion + --no-push"
mkdir -p "$WORK/init-repo/src" "$WORK/init-repo/build" "$WORK/init-repo/.git"
cat >"$WORK/init-repo/.gitignore" <<'EOF'
# comment line
*.log
!important.log
build/
EOF
cat >"$WORK/init-repo/.nvignore" <<'EOF'
*.tmp
EOF
echo "git internal" >"$WORK/init-repo/.git/config"
echo "skip me" >"$WORK/init-repo/debug.log"
echo "keep me" >"$WORK/init-repo/important.log"
echo "build artifact" >"$WORK/init-repo/build/out.o"
echo "nv ignored" >"$WORK/init-repo/secret.tmp"
echo "hello readme" >"$WORK/init-repo/README.md"
printf 'line 1\nline 2\nline 3\n' >"$WORK/init-repo/src/app.txt"

init_json="$("$NV" init "$SERVE" "$WORK/init-repo" -m "initial import" --json)"
assert_json "$init_json" "d.ref" "main" "init ref"
assert_json "$init_json" "d.files" "5" "init file count (README, src/app, .gitignore, .nvignore, important.log)"
init_rev="$(printf '%s' "$init_json" | json_eval "d.landed")"
[ -n "$init_rev" ] && [ "$init_rev" != "null" ] || fail "init did not land"

[ -z "$(cd "$WORK/init-repo" && "$NV" status)" ] || fail "init-repo status not clean after init"
status_json="$(cd "$WORK/init-repo" && "$NV" status --json)"
assert_json "$status_json" "d.changes.length" "0" "status json clean"
assert_json "$status_json" "d.base" "$init_rev" "status json base"

mkdir -p "$WORK/init-nopush"
echo "unpushed" >"$WORK/init-nopush/local.txt"
nopush_json="$("$NV" init "$SERVE" "$WORK/init-nopush" --ref scratch --no-push --json)"
assert_json "$nopush_json" "d.committed" "null" "init --no-push committed null"
assert_json "$nopush_json" "d.landed" "null" "init --no-push landed null"
[ "$(cd "$WORK/init-nopush" && "$NV" status)" = "A local.txt" ] || fail "init --no-push should leave local.txt as A"

echo "2. tracked files inside ignored patterns remain tracked + nested .gitignore"
printf 'tracked log v1\n' >"$WORK/tracked.log"
printf 'tracked build v1\n' >"$WORK/tracked.txt"
"$NV" write --server "$SERVE" --ref main \
  --put "tracked.log=$WORK/tracked.log" \
  --put "build/tracked.txt=$WORK/tracked.txt" \
  -m "add tracked ignored files" >/dev/null
(cd "$WORK/init-repo" && "$NV" sync >/dev/null)
echo "tracked log v2" >"$WORK/init-repo/tracked.log"
echo "tracked build v2" >"$WORK/init-repo/build/tracked.txt"
echo "still ignored" >"$WORK/init-repo/build/untracked.o"
echo "nested.skip" >"$WORK/init-repo/src/.gitignore"
echo "ignore nested" >"$WORK/init-repo/src/nested.skip"
st_out="$(cd "$WORK/init-repo" && "$NV" status)"
echo "$st_out" | grep -qx "M build/tracked.txt" || fail "tracked file inside ignored dir not tracked: $st_out"
echo "$st_out" | grep -qx "M tracked.log" || fail "tracked *.log not tracked: $st_out"
echo "$st_out" | grep -qx "A src/.gitignore" || fail "src/.gitignore not shown: $st_out"
echo "$st_out" | grep -q "untracked.o" && fail "untracked file inside ignored dir was not ignored"
echo "$st_out" | grep -q "nested.skip" && fail "nested .gitignore did not ignore nested.skip"
(cd "$WORK/init-repo" && "$NV" reset --hard >/dev/null && rm -f src/.gitignore src/nested.skip)

echo "3. nv write flags (--put, --exec, --link, --delete, @- stdin, --parent, --no-land, --json)"
printf '#!/bin/sh\necho hi\n' >"$WORK/run.sh"
printf 'alpha\nbeta\ngamma\n' >"$WORK/notes.txt"
write_json="$(printf 'from stdin!\n' | "$NV" write --server "$SERVE" --ref main \
  --put "notes.txt=$WORK/notes.txt" \
  --put "piped.txt=@-" \
  --exec "bin/run.sh=$WORK/run.sh" \
  --link "latest-notes=notes.txt" \
  --delete "important.log" \
  -m "flag write all kinds" --json)"
assert_json "$write_json" "d.landed.ref" "main" "write json landed ref"
write_rev="$(printf '%s' "$write_json" | json_eval "d.landed.changeset")"

unlanded_json="$(printf 'put temp.txt 5\nhello\n' | "$NV" write --server "$SERVE" --parent "$init_rev" --no-land -m "unlanded stdin write" --json)"
assert_json "$unlanded_json" "d.landed" "null" "write --no-land landed is null"
unlanded_rev="$(printf '%s' "$unlanded_json" | json_eval "d.changeset")"
[ "$("$NV" cat "$unlanded_rev" temp.txt --server "$SERVE")" = "hello" ] || fail "cat unlanded rev failed"

echo "4. nv cat (checkout-free --server, NV_SERVER, and working copy)"
assert_eq "$("$NV" cat main piped.txt --server "$SERVE")" "from stdin!" "cat --server piped.txt"
assert_eq "$(NV_SERVER="$SERVE" "$NV" cat main latest-notes)" "notes.txt" "cat NV_SERVER symlink"
(cd "$WORK/init-repo" && "$NV" sync >/dev/null)
assert_eq "$(cd "$WORK/init-repo" && "$NV" cat . piped.txt)" "from stdin!" "cat in working copy"

echo "5. nv ls (root, subdir, single file, -r/--recursive, --json)"
ls_root="$("$NV" ls main --server "$SERVE" --json)"
assert_json "$ls_root" "d.entries.some(e => e.name === 'src' && e.kind === 'dir')" "true" "ls root has dir src"
assert_json "$ls_root" "d.entries.some(e => e.name === 'latest-notes' && e.kind === 'link')" "true" "ls root has link"
ls_sub="$("$NV" ls main bin --server "$SERVE" --json)"
assert_json "$ls_sub" "d.entries.length === 1 && d.entries[0].kind === 'exec' && d.entries[0].path === 'bin/run.sh'" "true" "ls subdir exec"
ls_file="$("$NV" ls main bin/run.sh --server "$SERVE" --json)"
assert_json "$ls_file" "d.entries.length === 1 && d.entries[0].name === 'run.sh'" "true" "ls single file"
ls_rec="$(NV_SERVER="$SERVE" "$NV" ls main -r --json)"
assert_json "$ls_rec" "d.entries.some(e => e.path === 'src/app.txt') && d.entries.some(e => e.path === 'bin/run.sh')" "true" "ls recursive"
"$NV" ls main --server "$SERVE" | grep -q "dir" || fail "ls text missing dir"

echo "6. nv show (--stat zero blob fetches, full diff, --json)"
served_before="$(stat_of "$SERVE" served_objects)"
show_stat_json="$("$NV" show "$write_rev" --stat --server "$SERVE" --json)"
served_after="$(stat_of "$SERVE" served_objects)"
assert_eq "$served_after" "$served_before" "nv show --stat fetched zero blobs/objects from object store"
assert_json "$show_stat_json" "d.changeset" "$write_rev" "show --stat json changeset"
assert_json "$show_stat_json" "d.changes.every(c => c.diff === undefined)" "true" "show --stat json omits diff"
show_full_json="$("$NV" show "$write_rev" --server "$SERVE" --json)"
assert_json "$show_full_json" "d.changes.some(c => c.path === 'piped.txt' && c.diff.includes('+from stdin!'))" "true" "show full json diff"
"$NV" show "$write_rev" --server "$SERVE" | grep -q "+from stdin!" || fail "show text missing diff"

echo "7. nv diff (local, local --stat, server FROM TO, server REV, --stat zero blob fetches, --json)"
served_before="$(stat_of "$SERVE" served_objects)"
diff_stat_json="$("$NV" diff "$init_rev" "$write_rev" --stat --server "$SERVE" --json)"
served_after="$(stat_of "$SERVE" served_objects)"
assert_eq "$served_after" "$served_before" "nv diff FROM TO --stat fetched zero blobs"
assert_json "$diff_stat_json" "d.from" "$init_rev" "diff json from"
assert_json "$diff_stat_json" "d.to" "$write_rev" "diff json to"
assert_json "$diff_stat_json" "d.changes.some(c => c.path === 'piped.txt' && c.op === 'put')" "true" "diff --stat sees put"
assert_json "$diff_stat_json" "d.changes.some(c => c.path === 'important.log' && c.op === 'delete')" "true" "diff --stat sees delete"

diff_full="$("$NV" diff "$init_rev" "$write_rev" --server "$SERVE")"
echo "$diff_full" | grep -q -- "+from stdin!" || fail "server diff full missing +from stdin!"
echo "$diff_full" | grep -q -- "-keep me" || fail "server diff full missing -keep me"

diff_single_json="$("$NV" diff "$write_rev" --stat --server "$SERVE" --json)"
assert_json "$diff_single_json" "d.to" "$write_rev" "diff single rev to"

echo "8. nv clone --json, --sparse, --cache-bytes-max"
clone_json="$("$NV" clone "$SERVE" "$WORK/clone1" --cache-bytes-max 16777216 --json)"
assert_json "$clone_json" "d.ref" "main" "clone json ref"
assert_json "$clone_json" "d.base" "$write_rev" "clone json base"
[ -x "$WORK/clone1/bin/run.sh" ] || fail "cloned exec bit not preserved"
[ -L "$WORK/clone1/latest-notes" ] || fail "cloned symlink not preserved"

sparse_json="$("$NV" clone "$SERVE" "$WORK/clone-sparse" --sparse src --json)"
assert_json "$sparse_json" "d.files" "1" "sparse clone file count"
assert_json "$sparse_json" "d.sparse[0]" "src" "sparse clone json sparse"

echo "9. nv diff local (--stat, --json) + nv commit --json + nv land -m (one-shot) + conflict hint"
cd "$WORK/clone1"
echo "local line" >>notes.txt
local_diff_stat="$("$NV" diff --stat)"
assert_eq "$local_diff_stat" "M notes.txt" "local diff --stat"
local_diff_json="$("$NV" diff --json)"
assert_json "$local_diff_json" "d.changes.length === 1 && d.changes[0].diff.includes('+local line')" "true" "local diff --json"

commit_json="$("$NV" commit -m "commit notes" --json)"
assert_json "$commit_json" "d.changes" "1" "commit json changes"
land_json="$("$NV" land --json)"
assert_json "$land_json" "d.ref" "main" "land json ref"

echo "one shot line" >>notes.txt
oneshot_json="$("$NV" land -m "one shot commit and land" --json)"
assert_json "$oneshot_json" "d.committed !== null && d.landed.length === 1" "true" "land -m one-shot"

"$NV" clone "$SERVE" "$WORK/clone2" >/dev/null
sed -i 's/^alpha$/alpha by clone1/' "$WORK/clone1/notes.txt"
(cd "$WORK/clone1" && "$NV" land -m "clone1 alpha" >/dev/null)
sed -i 's/^alpha$/alpha by clone2/' "$WORK/clone2/notes.txt"
if (cd "$WORK/clone2" && "$NV" land -m "clone2 alpha" >"$WORK/conflict.out" 2>&1); then
  fail "expected conflict on clone2 land"
fi
grep -q "notes.txt" "$WORK/conflict.out" || fail "conflict output missing notes.txt"
grep -q "nv cat main notes.txt" "$WORK/conflict.out" || fail "conflict output missing actionable nv cat hint"
grep -q "nv diff . main" "$WORK/conflict.out" || fail "conflict output missing actionable nv diff hint"

echo "10. nv reset (soft and --hard, with and without REV)"
cd "$WORK/clone2"
reset_soft_json="$("$NV" reset --json)"
assert_json "$reset_soft_json" "d.dropped_pending" "1" "reset soft dropped pending"
assert_json "$reset_soft_json" "d.hard" "false" "reset soft hard=false"
assert_eq "$("$NV" status)" "M notes.txt" "after soft reset edit remains as M"
grep -q "^alpha by clone2$" notes.txt || fail "soft reset unexpectedly overwrote file"

reset_hard_json="$("$NV" reset --hard --json)"
assert_json "$reset_hard_json" "d.hard" "true" "reset --hard json"
[ -z "$("$NV" status)" ] || fail "working copy not clean after reset --hard"
grep -q "^alpha$" notes.txt || fail "reset --hard did not restore notes.txt"

reset_rev_json="$("$NV" reset "$init_rev" --hard --json)"
assert_json "$reset_rev_json" "d.base" "$init_rev" "reset REV --hard base"
[ ! -f notes.txt ] || fail "reset to init_rev did not remove notes.txt"
[ -f important.log ] || fail "reset to init_rev did not restore important.log"

sync_json="$("$NV" sync --json)"
assert_json "$sync_json" "d.up_to_date" "false" "sync after reset"
sync_uptodate="$("$NV" sync --json)"
assert_json "$sync_uptodate" "d.up_to_date" "true" "sync up to date"

echo "11. nv log (repo history & file history, checkout-free & --rev & --limit & --json)"
repo_log_json="$("$NV" log --server "$SERVE" --limit 3 --json)"
assert_json "$repo_log_json" "d.length" "3" "repo log --limit 3"
file_log_json="$("$NV" log notes.txt --server "$SERVE" --json)"
assert_json "$file_log_json" "d.length >= 3" "true" "file log notes.txt checkout-free"
old_log_json="$("$NV" log --rev "$init_rev" --server "$SERVE" --json)"
assert_json "$old_log_json" "d.length === 1 && d[0].changeset === '$init_rev'" "true" "log --rev init_rev"

echo "12. nv blame (checkout-free --server, --rev, --json)"
blame_json="$("$NV" blame notes.txt --server "$SERVE" --json)"
assert_json "$blame_json" "d.path" "notes.txt" "blame json path"
assert_json "$blame_json" "d.lines.length" "5" "blame json line count"
blame_old="$("$NV" blame notes.txt --rev "$write_rev" --server "$SERVE" --json)"
assert_json "$blame_old" "d.lines.length" "3" "blame --rev write_rev line count"

echo "13. nv branch, nv refs, nv cas"
br_json="$("$NV" branch feature/a --from main --server "$SERVE" --json)"
assert_json "$br_json" "d.name" "feature/a" "branch create name"
assert_json "$br_json" "d.created" "true" "branch created"
if "$NV" branch feature/a --from main --server "$SERVE" >/dev/null 2>&1; then
  fail "creating duplicate branch should fail"
fi
refs_json="$("$NV" refs feature/ --server "$SERVE" --json)"
assert_json "$refs_json" "d.length === 1 && d[0].name === 'feature/a'" "true" "refs prefix filter"
"$NV" branch --server "$SERVE" | grep -q "feature/a" || fail "nv branch list missing feature/a"

cas_ok="$("$NV" cas cas-ref none main --server "$SERVE" --json)"
assert_json "$cas_ok" "d.swapped" "true" "cas create ok"
cas_exit=0
cas_fail="$("$NV" cas cas-ref none main --server "$SERVE" --json)" || cas_exit=$?
assert_eq "$cas_exit" "1" "cas mismatch exit code 1"
assert_json "$cas_fail" "d.swapped" "false" "cas mismatch json swapped=false"
cas_swap="$("$NV" cas cas-ref main "$init_rev" --server "$SERVE" --json)"
assert_json "$cas_swap" "d.swapped" "true" "cas update ok"

echo "14. nv switch (create, switch back/forth, refuse pending/conflict)"
cd "$WORK/clone1"
sw_create="$("$NV" switch feat-switch -c --json)"
assert_json "$sw_create" "d.ref" "feat-switch" "switch -c ref"
assert_json "$sw_create" "d.created" "true" "switch -c created"
echo "only on feat-switch" >branch-only.txt
"$NV" land -m "add branch-only file" >/dev/null
sw_main="$("$NV" switch main --json)"
assert_json "$sw_main" "d.ref" "main" "switch to main"
assert_json "$sw_main" "d.removed" "1" "switch to main removed branch-only.txt"
[ ! -f branch-only.txt ] || fail "branch-only.txt still exists on main"

echo "conflicting untracked" >branch-only.txt
if "$NV" switch feat-switch >/dev/null 2>&1; then
  fail "switch should refuse conflicting local file"
fi
rm -f branch-only.txt

echo "pending edit" >>notes.txt
"$NV" commit -m "unlanded" >/dev/null
if "$NV" switch feat-switch >/dev/null 2>&1; then
  fail "switch should refuse pending commits"
fi
"$NV" reset --hard >/dev/null
"$NV" switch feat-switch >/dev/null
[ -f branch-only.txt ] || fail "branch-only.txt missing after switch back"

echo "15. nv merge-base, nv is-ancestor, nv rebase, nv merge"
base_tip="$("$NV" refs main --server "$SERVE" --json | json_eval "d.find(r => r.name === 'main').changeset")"
"$NV" branch div-a --from "$base_tip" --server "$SERVE" >/dev/null
"$NV" branch div-b --from "$base_tip" --server "$SERVE" >/dev/null
printf 'file a\n' | "$NV" write --server "$SERVE" --ref div-a --put "div_a.txt=@-" -m "commit on div-a" >/dev/null
printf 'file b\n' | "$NV" write --server "$SERVE" --ref div-b --put "div_b.txt=@-" -m "commit on div-b" >/dev/null

mb_json="$("$NV" merge-base div-a div-b --server "$SERVE" --json)"
assert_json "$mb_json" "d.merge_base" "$base_tip" "merge-base div-a div-b"
assert_eq "$("$NV" merge-base div-a div-b --server "$SERVE")" "$base_tip" "merge-base text"

anc_ok="$("$NV" is-ancestor "$base_tip" div-a --server "$SERVE" --json)"
assert_json "$anc_ok" "d.is_ancestor" "true" "is-ancestor true json"
assert_eq "$("$NV" is-ancestor "$base_tip" div-a --server "$SERVE")" "true" "is-ancestor true text"
anc_exit=0
anc_no="$("$NV" is-ancestor div-a div-b --server "$SERVE" --json)" || anc_exit=$?
assert_eq "$anc_exit" "1" "is-ancestor false exit code 1"
assert_json "$anc_no" "d.is_ancestor" "false" "is-ancestor false json"

rb_json="$("$NV" rebase div-b div-a --land rebased-ab --server "$SERVE" --json)"
assert_json "$rb_json" "d.landed.ref" "rebased-ab" "rebase --land ref"
assert_eq "$("$NV" cat rebased-ab div_a.txt --server "$SERVE")" "file a" "rebased-ab has div_a.txt"
assert_eq "$("$NV" cat rebased-ab div_b.txt --server "$SERVE")" "file b" "rebased-ab has div_b.txt"

mg_json="$("$NV" merge div-a div-b --land merged-ab -m "merge div-a and div-b" --server "$SERVE" --json)"
assert_json "$mg_json" "d.landed.ref" "merged-ab" "merge --land ref"
mg_show="$("$NV" show merged-ab --stat --server "$SERVE" --json)"
assert_json "$mg_show" "d.parents.length" "2" "merge changeset has 2 parents"
assert_eq "$("$NV" cat merged-ab div_a.txt --server "$SERVE")" "file a" "merged-ab has div_a.txt"
assert_eq "$("$NV" cat merged-ab div_b.txt --server "$SERVE")" "file b" "merged-ab has div_b.txt"
mg_log="$("$NV" log --rev merged-ab --server "$SERVE" --limit 10 --json)"
assert_json "$mg_log" "d.some(c => c.message === 'commit on div-a') && d.some(c => c.message === 'commit on div-b')" "true" "log walks both merge parents"

mg_onto="$("$NV" merge "$base_tip" div-b --onto div-a -m "merge with --onto" --server "$SERVE" --json)"
mg_onto_cs="$(printf '%s' "$mg_onto" | json_eval "d.changeset")"
assert_eq "$("$NV" cat "$mg_onto_cs" div_a.txt --server "$SERVE")" "file a" "merge --onto has div_a.txt"
assert_eq "$("$NV" cat "$mg_onto_cs" div_b.txt --server "$SERVE")" "file b" "merge --onto has div_b.txt"

echo "16. nv info (working copy and checkout-free)"
info_wc="$(cd "$WORK/clone1" && "$NV" info --json)"
assert_json "$info_wc" "d.healthy" "true" "info working copy healthy"
assert_json "$info_wc" "d.ref" "feat-switch" "info working copy ref"
assert_json "$info_wc" "d.tracked_files > 0" "true" "info working copy tracked_files"
info_remote="$("$NV" info --server "$SERVE" --json)"
assert_json "$info_remote" "d.healthy" "true" "info checkout-free healthy"
assert_json "$info_remote" "d.server" "$SERVE" "info checkout-free server"
(cd "$WORK/clone1" && "$NV" info | grep -q "health   ok") || fail "info text missing health ok"

echo "17. nv --version / -V and <subcommand> --help"
assert_eq "$("$NV" --version)" "nv 0.2.0" "nv --version prints nv 0.2.0"
assert_eq "$("$NV" -V)" "nv 0.2.0" "nv -V prints nv 0.2.0"
for cmd in clone land grep resolve completions ls write; do
  "$NV" "$cmd" --help | grep -q "usage: nv $cmd" || fail "nv $cmd --help missing usage"
  "$NV" "$cmd" -h | grep -q "usage: nv $cmd" || fail "nv $cmd -h missing usage"
  "$NV" help "$cmd" | grep -q "usage: nv $cmd" || fail "nv help $cmd missing usage"
done

echo "18. nv grep (checkout-free, path filter, -i, --limit, --json, binary skip)"
printf 'alpha\x00binary_needle\n' >"$WORK/bin_blob.dat"
"$NV" write --server "$SERVE" --ref main --put "assets/bin_blob.dat=$WORK/bin_blob.dat" -m "add binary blob" >/dev/null
grep_text="$("$NV" grep "alpha" main --server "$SERVE")"
printf '%s\n' "$grep_text" | grep -q "^notes.txt:1:alpha" || fail "nv grep text missing notes.txt:1:alpha"
if printf '%s\n' "$grep_text" | grep -q "assets/bin_blob.dat"; then
  fail "nv grep did not skip binary blob"
fi
grep_icase="$("$NV" grep "ALPHA" main --server "$SERVE" -i --json)"
assert_json "$grep_icase" "d.ignore_case === true && d.matches.some(m => m.path === 'notes.txt' && m.line === 1)" "true" "nv grep -i --json"
grep_path="$("$NV" grep "alpha" main notes.txt --server "$SERVE" --json)"
assert_json "$grep_path" "d.path === 'notes.txt' && d.matches.length === 1" "true" "nv grep path filter"
grep_limit="$("$NV" grep "e" main --server "$SERVE" --limit 2 --json)"
assert_json "$grep_limit" "d.matches.length === 2 && d.truncated === true" "true" "nv grep --limit 2"

echo "19. nv resolve (default markers, --ours, --theirs)"
(cd "$WORK/clone1" && "$NV" switch main >/dev/null && "$NV" sync >/dev/null)
(cd "$WORK/clone2" && "$NV" sync >/dev/null)
sed -i 's/^beta$/beta from clone1/' "$WORK/clone1/notes.txt"
echo "synced from upstream" >"$WORK/clone1/upstream_sync.txt"
(cd "$WORK/clone1" && "$NV" land -m "clone1 beta + upstream_sync" >/dev/null)
sed -i 's/^beta$/beta from clone2/' "$WORK/clone2/notes.txt"
if (cd "$WORK/clone2" && "$NV" land -m "clone2 beta" >/dev/null 2>&1); then
  fail "expected conflict before nv resolve markers"
fi
resolve_markers_json="$(cd "$WORK/clone2" && "$NV" resolve --json)"
assert_json "$resolve_markers_json" "d.mode === 'markers' && d.synced_written === 1 && d.resolved.length === 1 && d.resolved[0].path === 'notes.txt' && d.resolved[0].action === 'markers' && d.resolved[0].conflicts === 1" "true" "nv resolve markers json"
grep -q "^<<<<<<< ours$" "$WORK/clone2/notes.txt" || fail "missing <<<<<<< ours marker"
grep -q "^=======$" "$WORK/clone2/notes.txt" || fail "missing ======= marker"
grep -q "^>>>>>>> theirs$" "$WORK/clone2/notes.txt" || fail "missing >>>>>>> theirs marker"
[ -f "$WORK/clone2/upstream_sync.txt" ] || fail "non-conflicting upstream_sync.txt not synced during resolve"
assert_eq "$(cd "$WORK/clone2" && "$NV" status)" "M notes.txt" "status after resolve markers shows only M notes.txt"
printf 'alpha by clone1\nbeta resolved both\ngamma\nfourth line\none shot line\n' >"$WORK/clone2/notes.txt"
(cd "$WORK/clone2" && "$NV" land -m "land resolved markers" >/dev/null)
"$NV" cat main notes.txt --server "$SERVE" | grep -q "^beta resolved both$" || fail "resolved markers content did not land"

(cd "$WORK/clone1" && "$NV" sync >/dev/null)
sed -i 's/^gamma$/gamma clone1/' "$WORK/clone1/notes.txt"
(cd "$WORK/clone1" && "$NV" land -m "clone1 gamma" >/dev/null)
sed -i 's/^gamma$/gamma clone2 ours/' "$WORK/clone2/notes.txt"
if (cd "$WORK/clone2" && "$NV" land -m "clone2 gamma" >/dev/null 2>&1); then
  fail "expected conflict before nv resolve --ours"
fi
resolve_ours_json="$(cd "$WORK/clone2" && "$NV" resolve --ours --json)"
assert_json "$resolve_ours_json" "d.mode === 'ours' && d.resolved.length === 1 && d.resolved[0].action === 'ours'" "true" "nv resolve --ours json"
grep -q "^gamma clone2 ours$" "$WORK/clone2/notes.txt" || fail "resolve --ours did not keep local content"
(cd "$WORK/clone2" && "$NV" land -m "land ours resolution" >/dev/null)
"$NV" cat main notes.txt --server "$SERVE" | grep -q "^gamma clone2 ours$" || fail "resolved --ours content did not land"

(cd "$WORK/clone1" && "$NV" sync >/dev/null)
sed -i 's/^fourth line$/fourth line clone1/' "$WORK/clone1/notes.txt"
(cd "$WORK/clone1" && "$NV" land -m "clone1 fourth" >/dev/null)
sed -i 's/^fourth line$/fourth line clone2/' "$WORK/clone2/notes.txt"
if (cd "$WORK/clone2" && "$NV" land -m "clone2 fourth" >/dev/null 2>&1); then
  fail "expected conflict before nv resolve --theirs"
fi
resolve_theirs_json="$(cd "$WORK/clone2" && "$NV" resolve --theirs --json)"
assert_json "$resolve_theirs_json" "d.mode === 'theirs' && d.resolved.length === 1 && d.resolved[0].action === 'theirs'" "true" "nv resolve --theirs json"
grep -q "^fourth line clone1$" "$WORK/clone2/notes.txt" || fail "resolve --theirs did not accept upstream content"
[ -z "$(cd "$WORK/clone2" && "$NV" status)" ] || fail "working copy not clean after resolve --theirs"
both_exit=0
(cd "$WORK/clone2" && "$NV" resolve --ours --theirs >/dev/null 2>&1) || both_exit=$?
assert_eq "$both_exit" "2" "resolve --ours --theirs rejected with exit 2"

echo "20. nv completions (bash, zsh, fish)"
"$NV" completions bash | grep -q "_nv_completions" || fail "bash completions missing function"
"$NV" completions bash | grep -q "resolve" || fail "bash completions missing resolve"
"$NV" completions bash | grep -q "grep" || fail "bash completions missing grep"
"$NV" completions zsh | grep -q "#compdef nv" || fail "zsh completions missing header"
"$NV" completions zsh | grep -q "resolve:" || fail "zsh completions missing resolve"
"$NV" completions fish | grep -q "complete -c nv" || fail "fish completions missing complete"
"$NV" completions fish | grep -q "completions" || fail "fish completions missing completions"
bad_shell_exit=0
"$NV" completions tcsh >/dev/null 2>&1 || bad_shell_exit=$?
assert_eq "$bad_shell_exit" "2" "invalid completion shell exits 2"

echo "e2e-cli: PASS"
