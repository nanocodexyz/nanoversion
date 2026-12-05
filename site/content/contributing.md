---
title: Contributing
eyebrow: 10 · Internals
lead: Engineering rules from AGENTS.md, the native + wasm32 scripts/check gate, the deterministic simulator, all 12 checked invariants, and all 24 planted canaries (20 core + 4 store).
slug: contributing
---

## Engineering rules (`AGENTS.md`)

- **Rust, std only:** Zero external Rust dependencies. SHA-256, HTTP/1.1, LZ77 + Huffman compression, S3 SigV4, Postgres wire protocol v3, and the `wasm32` step-machine ABI are implemented in-tree.
- **TigerStyle:** Assert internal invariants, return typed errors for outside input, name every bound with its unit last (e.g. `blob_bytes_max`, `log_segment_bytes_max`, `mailbox_lands_max`), and iterate deterministically (`BTreeMap`, sorted `Vec`) wherever order reaches bytes, the wire, or a decision.
- **Pure core:** `crates/core` reads no wall clock, randomness, environment, network, or disk—enabling it to compile directly for `wasm32-unknown-unknown`.
- **Strict immutability & explicit bounds:** Every limit lives in `Config` or a protocol constant and returns `Refusal::Full` naming the bound.
- **O(change) scaling:** Commit, rebase, and land scale with the size of the change, never the repository or history size.
- **No comments or unit tests:** The deterministic simulator is the test suite.

## The gate: `scripts/check`

Every commit pushed to `master` must pass `scripts/check`, which validates native and `wasm32-unknown-unknown` builds alongside the simulator sweep and all 24 canaries:

```cli title="Run full quality gate"
$ ./scripts/check
# runs:
#   cargo fmt --all --check
#   cargo clippy --release --workspace --all-targets -- -D warnings
#   cargo build --release --workspace
#   cargo clippy --release --target wasm32-unknown-unknown -p nanoversion-core -p nanoversion-wasm -- -D warnings
#   cargo build --release --target wasm32-unknown-unknown -p nanoversion-core -p nanoversion-wasm
#   bin/nanoversion-sim/sweep.sh 200 400
ok: seeds 0..200 steps 400: ok ...
ok: canaries: 24 caught, 0 survived
```

## Deterministic simulator (`nanoversion-sim`)

```text title="Simulator CLI"
nanoversion-sim [--seed N | --seeds A..B] [--steps M] [--canary NAME | --store-canary NAME | --canaries] [--verbose]
```

- Runs every seed **twice** with its seeded `xoshiro256**` PRNG to prove bitwise determinism (`Invariant::Determinism`).
- Exercises core operations over `FramedStore` + `FaultStore` (with randomized LZ chain steps, delta depth, cache size, dictionary training threshold), batched land combining (`batch.rs`), the `wasm32` step machine (`edge.rs`), frame/segment corruption & torn tails (`frames.rs`), and 3 concurrent handles over a 2-shard `log:` store (`stores.rs`).

### All 12 system invariants (9 core + 3 store)

| Invariant | What it proves after every step and sweep |
| --- | --- |
| **Forward** | Every new ref head descends from the previous head with strictly higher generation; no landed head ever leaves main's ancestry. |
| **Model** | Files at every head match an independent O(n^2) LCS diff3 + path-slot reference model; `Conflict`, `AlreadyPresent`, `Contended`, and combiner outcomes/previous heads match the reference. |
| **Derived** | Generation, `is_ancestor`, and `merge_base` equal a reference DAG; rebuilding root tree, history, and blame from scratch in a fresh blobs+changesets-only store produces identical bytes. |
| **Addressing** | Every `Blob`, `Tree`, and `Changeset` is keyed by its SHA-256; trees are sorted, valid, non-empty, with exact byte totals and no dangling hashes. |
| **BlameHistory** | Blame covers every line once matching last-touch; history matches newest-first lineage. |
| **Cost** | Store operations for commit, rebase, land, merge, and batched combiner rounds stay within O(changes x depth) bounds—independent of history length and stack replays. |
| **Diff** | Applying `diff(a, b)` to `a` gives `b`; diff is sorted, has no no-ops, and equals the committed change list. |
| **Frame** | Delta depth <= `delta_depth_max`, fresh encode/decode round-trip with and without dictionary, refusal one byte under raw length, mutated frames never expand past bound, and segment records survive or reject torn tails / bit flips via CRC-32. |
| **Edge** | Every `crates/wasm` step replays identically across R2 fetch rounds, produces the exact same response as direct `RepoService`, and never answers after recording a store miss. |
| **StoreObjects** | Three concurrent handles over a 2-shard `log:` store observe every committed object across peer refreshes and reject conflicting rewrites. |
| **StoreRecovery** | Reopening a sealed + unsealed `log:` store recovers every object and sealed `.index` entry without loss. |
| **StoreRefs** | Multi-handle ref CAS obeys expected-value checks and sorted `list_refs` against the store model. |

## All 24 planted canaries (20 core + 4 store)

Every invariant is paired with planted one-line gated bugs in `crates/core/src/repo.rs` (`Canary::PLANTED`) and `crates/stores/src/lib.rs` (`StoreCanary::PLANTED`). `nanoversion-sim --canaries` verifies every single one is caught by its target invariant across seeds `0..64` (1,000 steps).

| Canary name | Flag | Target invariant | Planted bug |
| --- | --- | --- | --- |
| `tree-skips-delete` | `--canary` | `Model` | Drops a file delete when updating a content tree |
| `rebase-drops-theirs` | `--canary` | `Model` | Drops upstream changes during rebase |
| `combiner-drops-candidate` | `--canary` | `Model` | Drops a candidate from a combined land round |
| `combiner-skips-rebase` | `--canary` | `Model` | Reuses a prepared candidate across overlapping upstream edits |
| `combiner-misreports-previous` | `--canary` | `Model` | Reports the wrong previous head for a stacked land caller |
| `commit-skips-blob-check` | `--canary` | `Addressing` | Skips checking referenced blobs exist on commit |
| `tree-keeps-empty-directory` | `--canary` | `Addressing` | Leaves an empty directory entry in a Merkle tree |
| `land-skips-cas` | `--canary` | `Forward` | Overwrites ref head without compare-and-swap check |
| `blame-off-by-one` | `--canary` | `BlameHistory` | Shifts blame line range offset by one |
| `skip-list-wrong-jump` | `--canary` | `Derived` | Computes a wrong power-of-two skip-list jump |
| `generation-ignores-second-parent` | `--canary` | `Derived` | Ignores second parent when computing merge generation |
| `lazy-tree-skips-change` | `--canary` | `Derived` | Drops a change along the from-scratch derivation path |
| `land-replays-history` | `--canary` | `Cost` | Performs O(history) work during land |
| `combiner-replays-stack` | `--canary` | `Cost` | Rebuilds root trees per stacked changeset instead of one union rewrite |
| `diff-ignores-kind` | `--canary` | `Diff` | Ignores file/executable/symlink kind change in diff |
| `lz-distance-off-by-one` | `--canary` | `Frame` | Offsets LZ77 match back-reference distance by one |
| `frame-skips-bytes-max` | `--canary` | `Frame` | Skips raw-length bound check before allocating decode buffer |
| `segment-skips-checksum` | `--canary` | `Frame` | Skips CRC-32 verification when reading a segment record |
| `delta-depth-unbounded` | `--canary` | `Frame` | Allows tree delta chains past `delta_depth_max` |
| `step-answers-on-miss` | `--canary` | `Edge` | Returns an HTTP answer from `nv_step` even after an uncached store miss |
| `log-skips-peer-refresh` | `--store-canary` | `StoreObjects` | Skips rescanning peer unsealed tails on a `LogStore` miss |
| `log-seal-drops-last-entry` | `--store-canary` | `StoreRecovery` | Drops the final entry when writing a sealed `.index` |
| `log-cas-ignores-expected` | `--store-canary` | `StoreRefs` | Overwrites `LogStore` ref without checking expected hash |
| `shards-route-gets-by-second-byte` | `--store-canary` | `StoreObjects` | Routes `ShardedStore` gets by a different key byte than puts |

## Git and swarm workflow

- **Master only:** Push small, verified commits straight to `master`; no pull requests or feature branches.
- **Rebase before every push:** Run `git pull --rebase origin master && git push origin HEAD:master`. Never force-push.
- **Conventional commits:** Use `type(scope): summary`, blank line, why and verification measurements. Public repository: no internal links or private details.
