---
title: Contributing
eyebrow: 09 · Internals
lead: Engineering rules from AGENTS.md, the scripts/check quality gate, the deterministic simulator, all 10 checked invariants (7 core + 3 store), and the 15 planted canaries.
slug: contributing
---

## Engineering rules (`AGENTS.md`)

- **Rust, std only:** Zero dependencies outside this workspace. SHA-256, HTTP/1.1, S3 SigV4, and Postgres wire protocol v3 are implemented in-tree. Adding an external dependency requires justifying its cost and why `std` cannot suffice in the commit message.
- **TigerStyle:** Assert internal invariants, return typed errors for outside input, name every bound with its unit last (e.g. `blob_bytes_max`, `ref_lock_wait_ms`), and iterate deterministically (`BTreeMap`, sorted `Vec`) wherever order reaches bytes, the wire, or a decision.
- **Pure core:** `crates/core` reads no wall clock, randomness, environment, network, or disk. Time arrives in the changeset; storage enters solely through `ObjectStore` and `RefStore`.
- **Strict immutability:** Every object is content-addressed or keyed by a deterministic function of immutable inputs. Putting different bytes under an existing key panics in `MemoryStore` and returns `StoreError::Corrupt` on external backends.
- **Explicit bounds:** Every limit lives in `Config` or a named constant. Reaching a bound returns `Refusal::Full` naming the bound—never a silent drop or truncation.
- **O(change) scaling:** Commit, rebase, and land cost scales with the size of the change, never the size of the repository or its history.
- **No comments or unit tests:** Keep code self-explanatory without comments or unit tests. The deterministic simulator is the test suite.

## The gate: `scripts/check`

Every commit pushed to `master` must pass `scripts/check`:

```cli title="Run formatting, clippy, release build, sim sweep, and all canaries"
$ ./scripts/check
# runs:
#   cargo fmt --all --check
#   cargo clippy --release --workspace --all-targets -- -D warnings
#   cargo build --release --workspace
#   bin/nanoversion-sim/sweep.sh 200 400
ok: seeds 0..200 steps 400: ok ...
ok: canaries: 15 caught, 0 survived
```

Override the sweep size with `SWEEP_SEEDS` and `SWEEP_STEPS`, or run the HTTP/tier end-to-end script directly:

```cli title="Run deep simulator sweep and e2e test"
$ SWEEP_SEEDS=2000 SWEEP_STEPS=1000 ./bin/nanoversion-sim/sweep.sh
$ ./scripts/e2e.sh
ok: e2e: PASS
```

## Deterministic simulator (`nanoversion-sim`)

```text title="Simulator CLI"
nanoversion-sim [--seed N | --seeds A..B] [--steps M] [--canary NAME | --store-canary NAME | --canaries] [--verbose]
```

- Uses its own seeded `xoshiro256**` PRNG (default 1,000 steps). Every seed runs **twice** and asserts that the digest of all outcomes and final store contents match bit-for-bit (`Invariant::Determinism`).
- `FaultStore` wraps `MemoryStore` and injects seeded `Unavailable` and `Timeout` errors on gets, puts, and CAS calls—including outcome-unknown puts/CAS—plus concurrent head races between rebase and CAS.
- Simulates 2 to 32 virtual agents editing hot shared files, per-agent files, nested directories, deletes, chmod, symlinks, binary files, trailing-newline toggles, Unicode lines, file/directory replacements, and 2-4 layer merge stacks.
- Any violation prints `violation invariant=X seed=N step=S` and a single-command replay invocation.

### System invariants (7 core + 3 store)

| Invariant | What it proves after every step and full sweep |
| --- | --- |
| **Forward** | Every new ref head descends from the previous head with a strictly higher generation; no landed head ever leaves main's ancestry. |
| **Model** | Files at every head equal an independent reference model (O(n^2) LCS diff3 + slot merge rules). `Conflict`, `AlreadyPresent`, and `Contended` are accepted only when the reference agrees. |
| **Derived** | Generation, `is_ancestor`, and `merge_base` match a reference DAG. Recomputing root tree, history, and blame from scratch in a fresh store holding only blobs and changesets produces identical bytes. |
| **Addressing** | Every `Blob`, `Tree`, and `Changeset` is keyed by its SHA-256 hash; changesets round-trip; trees are sorted with valid names, no empty dirs, exact byte totals, and no dangling hashes. |
| **BlameHistory** | Blame covers every line exactly once matching last-touch in the reference; history matches newest-first lineage ending at a delete or earlier directory. |
| **Cost** | `put_blob` <= 1 store op; commit, rebase, land, and merge stay within `attempts * (32 + skip_levels + 6 * changes * (depth + 1)) + 4 * staleness`—independent of history length. |
| **Diff** | Applying `diff(a, b)` to `a` produces `b`; diff is sorted, contains no no-ops, and equals the committed change list. |
| **StoreObjects** | Three concurrent handles over a two-shard `log:` store observe every committed object across peer refreshes and reject conflicting rewrites. |
| **StoreRecovery** | Reopening a sealed + unsealed `log:` store recovers every object and index entry without loss. |
| **StoreRefs** | Multi-handle ref CAS obeys expected-value checks and sorted `list_refs` against the store model. |

## Planted canaries

Every new invariant ships with a `Canary` variant in `crates/core/src/repo.rs`—a one-line gated bug placed where the guarded logic lives. `nanoversion-sim --canaries` spawns each canary in its own child process across seeds `0..64` (1,000 steps) and requires every single one to be caught by its intended invariant.

| Canary name | Intended invariant | Bug planted |
| --- | --- | --- |
| `tree-skips-delete` | `Model` | Drops a file deletion when building a content tree |
| `rebase-drops-theirs` | `Model` | Drops upstream changes during rebase |
| `commit-skips-blob-check` | `Addressing` | Skips verifying referenced blobs exist on commit |
| `land-skips-cas` | `Forward` | Overwrites ref head without compare-and-swap check |
| `blame-off-by-one` | `BlameHistory` | Shifts blame line range offset by one |
| `skip-list-wrong-jump` | `Derived` | Computes an incorrect power-of-two skip-list jump |
| `generation-ignores-second-parent` | `Derived` | Ignores second parent when computing merge generation |
| `land-replays-history` | `Cost` | Performs O(history) work during land |
| `diff-ignores-kind` | `Diff` | Ignores file/executable/symlink kind change in diff |
| `tree-keeps-empty-directory` | `Addressing` | Retains empty directory entries in Merkle trees |
| `lazy-tree-skips-change` | `Derived` | Drops a change only along the from-scratch derivation path |
| `log-skips-peer-refresh` | `StoreObjects` | `StoreCanary`: skips rescanning peer unsealed tails on miss |
| `log-seal-drops-last-entry` | `StoreRecovery` | `StoreCanary`: omits the final record when writing a sealed `.index` |
| `log-cas-ignores-expected` | `StoreRefs` | `StoreCanary`: overwrites ref without validating expected hash |
| `shards-route-gets-by-second-byte` | `StoreObjects` | `StoreCanary`: routes gets by a different byte than puts |

## Git and swarm workflow

- **Master only:** No pull requests or feature branches; push small, verified commits directly to `master`.
- **Rebase before every push:** Always run `git pull --rebase origin master && git push origin HEAD:master`. Never force-push or rewrite another agent's commit.
- **Conventional commits:** Use `type(scope): summary`, followed by a blank line explaining why and the verification commands or benchmark measurements behind it. This repository is public: include no internal links or private details.
