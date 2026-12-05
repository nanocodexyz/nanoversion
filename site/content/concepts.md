---
title: Concepts
eyebrow: 03 · Guide
lead: How nanoversion represents work as immutable changesets, computes trees and history lazily as derived data, rebases and lands on the server, and proves correctness with a deterministic simulator.
slug: concepts
---

## Changesets

In nanoversion, the authoritative unit of work is a **changeset** (modeled on Mononoke's Bonsai changeset and Scion's WAL entry). Unlike a git commit, which points to a full snapshot tree, a changeset records only the sorted list of file paths that changed relative to its first parent:

- `parents`: 0 to 2 parent changeset hashes. The first parent defines the main line.
- `author`, `message`, `time_ms`: caller-supplied metadata (`crates/core` never reads a wall clock).
- `changes`: strictly sorted, deduplicated list of `Put { path, kind, blob, bytes }` (`File`, `Executable`, or `Symlink`) and `Delete { path }`.

Its ID is the SHA-256 of its canonical binary encoding (`Changeset::encode`, version `1`). Because changesets and blobs are immutable and content-addressed, creating a changeset takes no locks, moves no refs, and costs O(changes) regardless of repository size.

<!-- raw -->
<div class="nv-changeset-card">
  <div class="nv-changeset-top">
    <span class="nv-cs-glyph">
      <span class="nv-cs-hex">9f4c8b1e2a10</span>
      <span class="nv-cs-gen">gen 10,042</span>
      <span class="nv-cs-delta-put">+2 Put</span>
      <span class="nv-cs-delta-del">-1 Del</span>
    </span>
    <span class="nv-ref-badge">ref: main</span>
    <span class="nv-tier-badge">Namespace::Changeset</span>
  </div>
  <div class="nv-changeset-rows">
    <span class="nv-changeset-k">parents</span><span>[ 7e10a39c44b2 ]</span>
    <span class="nv-changeset-k">author</span><span>agent-14</span>
    <span class="nv-changeset-k">message</span><span>feat(core): tighten skip-list jump bound</span>
    <span class="nv-changeset-k">changes</span><span>+ Put(crates/core/src/ancestry.rs, File, b41f..90, 4120 B)<br>+ Put(crates/core/src/land.rs, File, 09cc..11, 2890 B)<br>- Delete(crates/core/src/legacy.rs)</span>
  </div>
</div>
<!-- /raw -->

## Derived data

Everything that is not a blob or a changeset is **derived data**. Each derived type is a pure, deterministic function of a changeset and its parents' derived values, stored under `Namespace::Derived(kind)`. Any server can compute it lazily on first read and write it back to the object store; two servers given the same changesets always produce byte-for-byte identical derived objects.

| Kind | Namespace | Key | What it stores and why |
| --- | --- | --- | --- |
| Root tree | `Derived(1)` + `Tree` | Changeset ID | Content Merkle directory tree built by rewriting only directories along changed paths. Unchanged subtrees keep their hash and deduplicate across commits. |
| History tree | `Derived(2)` + `Tree` | Changeset ID | Same Merkle shape, but each leaf holds the changeset ID that last touched that path. `history(cs, path)` jumps straight from change to prior change without scanning intervening commits. |
| Ancestry & skip list | `Derived(3)` | Changeset ID | `generation`, `depth`, `merges`, parent hashes, and power-of-two first-parent skip pointers (`SKIPS_MAX = 64`). Enables O(log n) `is_ancestor` and `merge_base`. |
| Blame | `Derived(4)` | Hash(changeset ID, path) | Line-owner ranges `(start, count, changeset)` computed only at changesets that modified the file, from the prior change's blame plus a line diff. |

<!-- raw -->
<div class="nv-tree">
  <div class="nv-tree-title">Merkle root tree rewrite — editing crates/core/src/land.rs rewrites only highlighted nodes</div>
  <div class="nv-tree-row" data-state="rewritten"><span class="nv-tree-branch"></span><span class="nv-tree-dir">/</span><span class="nv-tree-hash">tree 88a1..f0 (rewritten)</span></div>
  <div class="nv-tree-row" data-state="shared"><span class="nv-tree-branch">├── </span><span class="nv-tree-dir">bin/</span><span class="nv-tree-hash">tree 3c91..02 (shared subtree)</span></div>
  <div class="nv-tree-row" data-state="rewritten"><span class="nv-tree-branch">├── </span><span class="nv-tree-dir">crates/</span><span class="nv-tree-hash">tree 4d22..7b (rewritten)</span></div>
  <div class="nv-tree-row" data-state="rewritten"><span class="nv-tree-branch">│   ├── </span><span class="nv-tree-dir">core/src/</span><span class="nv-tree-hash">tree c019..8e (rewritten)</span></div>
  <div class="nv-tree-row" data-state="rewritten"><span class="nv-tree-branch">│   │   ├── </span><span class="nv-tree-file">land.rs</span><span class="nv-tree-hash">blob 09cc..11 (new)</span></div>
  <div class="nv-tree-row" data-state="shared"><span class="nv-tree-branch">│   │   └── </span><span class="nv-tree-file">repo.rs</span><span class="nv-tree-hash">blob 77e0..a4 (shared)</span></div>
  <div class="nv-tree-row" data-state="shared"><span class="nv-tree-branch">│   └── </span><span class="nv-tree-dir">protocol/</span><span class="nv-tree-hash">tree 55ab..19 (shared subtree)</span></div>
  <div class="nv-tree-row" data-state="shared"><span class="nv-tree-branch">└── </span><span class="nv-tree-dir">docs/</span><span class="nv-tree-hash">tree e12f..6c (shared subtree)</span></div>
</div>
<!-- /raw -->

```callout tip
The simulator verifies derived data by copying only raw `Blob` and `Changeset` objects into a fresh empty store, recomputing root trees, generations, history, and blame from scratch, and asserting byte-for-byte equality.
```

## Server-side rebase and land

In a swarm of agents, a base commit is often stale before the agent finishes editing. Instead of pulling the world to the client and rebasing a local worktree, nanoversion rebases and lands on the server:

1. **Three-way path decision (`Repo::rebase`):** For every changed path in the changeset, compare the slot at `base` (first parent), `ours`, and `onto`. If untouched upstream, take ours; if identical upstream, keep upstream; if both edited text files, run a three-way line merge (diff3). File/directory swaps succeed when the changeset deletes what is in the way; colliding edits or same-line edits return `Refusal::Conflict` with the exact list of paths.
2. **Idempotent no-op detection:** If every change in the changeset is already present in `onto`, rebase returns `Refusal::AlreadyPresent { onto }` (HTTP 409, wire tag 8). The `nv land` client recognizes this and advances the working copy base to `onto`.
3. **Compare-and-swap loop (`Repo::land`):** Read the ref head, rebase onto it if the head moved, and call `RefStore::compare_and_swap(ref, head, candidate)`. On a lost CAS race, retry up to `land_attempts_max` (default 16), then return `Refusal::Contended`. If a CAS outcome is unknown due to a timeout, a retry detects the landed changeset cleanly.

<!-- raw -->
<div class="nv-timeline">
  <div class="nv-timeline-head">
    <strong>Concurrent land timeline on <span class="nv-ref-badge">main</span></strong>
    <span class="nv-cs-gen">2 agents · stale base 7e10a39c · zero global locks</span>
  </div>
  <div class="nv-timeline-steps">
    <div class="nv-timeline-step" data-status="landed">
      <span class="nv-timeline-time">t + 0.0 ms</span>
      <span class="nv-timeline-actor">agent-A</span>
      <span>commits <code>a110..</code> (edits <code>src/d1/f1.txt</code> + top of <code>shared.txt</code>) on base <code>7e10..</code></span>
    </div>
    <div class="nv-timeline-step" data-status="cas">
      <span class="nv-timeline-time">t + 0.2 ms</span>
      <span class="nv-timeline-actor">agent-A</span>
      <span><code>CAS(main, 7e10.., a110..)</code> -> <strong>won</strong> (rebased: false, attempts: 1)</span>
    </div>
    <div class="nv-timeline-step" data-status="retry">
      <span class="nv-timeline-time">t + 0.3 ms</span>
      <span class="nv-timeline-actor">agent-B</span>
      <span>reads <code>main == a110..</code> (moved past base <code>7e10..</code>); triggers server-side rebase</span>
    </div>
    <div class="nv-timeline-step" data-status="rebase">
      <span class="nv-timeline-time">t + 0.4 ms</span>
      <span class="nv-timeline-actor">nv-server</span>
      <span>3-way merges <code>shared.txt</code> (disjoint lines) + keeps <code>src/d2/new.txt</code> -> produces <code>b92e..</code></span>
    </div>
    <div class="nv-timeline-step" data-status="landed">
      <span class="nv-timeline-time">t + 0.5 ms</span>
      <span class="nv-timeline-actor">agent-B</span>
      <span><code>CAS(main, a110.., b92e..)</code> -> <strong>won</strong> (rebased: true, attempts: 1)</span>
    </div>
  </div>
</div>
<!-- /raw -->

## Want-only fetch and identical-RPC tiers

Git negotiates have/want graphs and builds custom compressed packfiles per client. nanoversion clients never announce what they have:

1. Ask `serve` for `GET /v1/ref/main` and `GET /v1/root-tree/{hash}`.
2. Walk directory trees level by level, checking the local cache (`.nv/cache`) first and requesting only missing tree hashes (and only under `--sparse` prefixes) via `POST /v1/objects`.
3. Batch-fetch missing blob hashes via `POST /v1/objects`, verifying SHA-256 on arrival.

Because every object request is keyed by an immutable hash, `nv-server daemon` (per-node disk LRU), `nv-server cache` (regional memory LRU), and `nv-server serve` (authoritative) all expose the exact same two object endpoints. Both cache tiers coalesce concurrent in-flight misses for the same key into a single upstream batch fetch.

## Refs

Refs are the only mutable state in the system. Following Scion's design, nanoversion discourages per-developer feature branches in favor of a small number of refs (`main`, `deploy/prd`, release refs). Ref names are ASCII alphanumeric plus `-`, `_`, `.`, `/`, max 255 bytes in the protocol (200 bytes in `stores::Config`), with no empty, `.`, or `..` segments. Moving a ref always goes through `RefStore::compare_and_swap`.

## The deterministic simulator

nanoversion has no traditional unit tests. Instead, `bin/nanoversion-sim` is a deterministic simulation harness using a seeded `xoshiro256**` PRNG and a `FaultStore` that injects `Unavailable` and `Timeout` errors (including outcome-unknown puts and CAS races) across 2 to 32 concurrent virtual agents. Every seed runs twice to verify bitwise determinism, checks 7 system invariants against an independent reference model, and proves the test suite's own teeth by catching all 11 planted `Canary` bugs. See [Contributing](/contributing/) for the full invariant and canary tables.
