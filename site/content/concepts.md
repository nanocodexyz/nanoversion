---
title: Concepts
eyebrow: 03 · Guide
lead: Changesets, recursive derived data, per-ref land combining, compressed object frames with trained dictionaries and tree deltas, identical-RPC tiers, and the deterministic simulator.
slug: concepts
---

## Changesets

In nanoversion, the authoritative unit of work is a **changeset** (modeled on Mononoke's Bonsai changeset and Scion's WAL entry). Instead of pointing to a full snapshot tree, a changeset records only the sorted list of file paths that changed relative to its first parent:

- `parents`: 0 to 2 parent changeset hashes. The first parent defines the main line.
- `author`, `message`, `time_ms`: caller-supplied metadata (`crates/core` reads no wall clock).
- `changes`: strictly sorted, deduplicated list of `Put { path, kind, blob, bytes }` (`File`, `Executable`, or `Symlink`) and `Delete { path }`.

Its ID is the SHA-256 of its canonical binary encoding (`Changeset::encode`, version `1`). Creating a changeset takes no locks, moves no refs, and costs O(changes) regardless of repository size.

<!-- raw -->
<div class="nv-changeset-card">
  <div class="nv-changeset-top">
    <span class="nv-cs-glyph">
      <span class="nv-cs-hex">9f4c8b1e2a10</span>
      <span class="nv-cs-gen">gen 1,002,200</span>
      <span class="nv-cs-delta-put">+2 Put</span>
      <span class="nv-cs-delta-del">-1 Del</span>
    </span>
    <span class="nv-ref-badge">ref: main</span>
    <span class="nv-tier-badge">Namespace::Changeset</span>
  </div>
  <div class="nv-changeset-rows">
    <span class="nv-changeset-k">parents</span><span>[ 7e10a39c44b2 ]</span>
    <span class="nv-changeset-k">author</span><span>agent-14</span>
    <span class="nv-changeset-k">message</span><span>feat(core): land lane caches decoded trees across rounds</span>
    <span class="nv-changeset-k">changes</span><span>+ Put(crates/core/src/combine.rs, File, b41f..90, 18420 B)<br>+ Put(crates/core/src/cache.rs, File, 09cc..11, 2140 B)<br>- Delete(crates/core/src/legacy.rs)</span>
  </div>
</div>
<!-- /raw -->

## Derived data

Everything outside blobs and changesets is **derived data**, computed recursively and deterministically from immutable inputs under `Namespace::Derived(kind)`. Any server computes identical bytes and caches them forever.

| Kind | Namespace | Key | What it stores and why |
| --- | --- | --- | --- |
| Root tree | `Derived(1)` + `Tree` | Changeset ID | Content Merkle directory tree built by rewriting only directories on changed paths. Unchanged subtrees share hashes and deduplicate across commits. |
| History tree | `Derived(2)` + `Tree` | Changeset ID | Same Merkle shape where each leaf stores the last-touch changeset ID. Built off the land lane by a background worker (or lazily on first query). |
| Ancestry & skip list | `Derived(3)` | Changeset ID | `generation`, `depth`, `merges`, parents, and power-of-two first-parent skip pointers (`SKIPS_MAX = 64`). Answers `is_ancestor` in 12 µs over 1,000,000 changesets. |
| Blame | `Derived(4)` | Hash(changeset ID, path) | Line-owner ranges computed once per change from the prior change's blame plus a line diff; warm lookups take 15 µs at 1M depth. |
| Compression dictionary | `Derived(200)` | First 8 bytes of dict hash | Trained 64 KiB content + two Huffman table sets pinned by ref `nv/dictionary` via CAS. |

<!-- raw -->
<div class="nv-tree">
  <div class="nv-tree-title">Merkle root tree rewrite — editing crates/core/src/combine.rs rewrites only highlighted nodes</div>
  <div class="nv-tree-row" data-state="rewritten"><span class="nv-tree-branch"></span><span class="nv-tree-dir">/</span><span class="nv-tree-hash">tree 88a1..f0 (rewritten)</span></div>
  <div class="nv-tree-row" data-state="shared"><span class="nv-tree-branch">├── </span><span class="nv-tree-dir">bin/</span><span class="nv-tree-hash">tree 3c91..02 (shared subtree)</span></div>
  <div class="nv-tree-row" data-state="rewritten"><span class="nv-tree-branch">├── </span><span class="nv-tree-dir">crates/</span><span class="nv-tree-hash">tree 4d22..7b (rewritten)</span></div>
  <div class="nv-tree-row" data-state="rewritten"><span class="nv-tree-branch">│   ├── </span><span class="nv-tree-dir">core/src/</span><span class="nv-tree-hash">tree c019..8e (rewritten)</span></div>
  <div class="nv-tree-row" data-state="rewritten"><span class="nv-tree-branch">│   │   ├── </span><span class="nv-tree-file">combine.rs</span><span class="nv-tree-hash">blob b41f..90 (new)</span></div>
  <div class="nv-tree-row" data-state="shared"><span class="nv-tree-branch">│   │   └── </span><span class="nv-tree-file">repo.rs</span><span class="nv-tree-hash">blob 77e0..a4 (shared)</span></div>
  <div class="nv-tree-row" data-state="shared"><span class="nv-tree-branch">│   └── </span><span class="nv-tree-dir">protocol/</span><span class="nv-tree-hash">tree 55ab..19 (shared subtree)</span></div>
  <div class="nv-tree-row" data-state="shared"><span class="nv-tree-branch">└── </span><span class="nv-tree-dir">workers/</span><span class="nv-tree-hash">tree e12f..6c (shared subtree)</span></div>
</div>
<!-- /raw -->

## Server-side rebase and land combining

When hundreds of agents land on one hot ref concurrently, uncoordinated per-request CAS retries cause lost races and wasted rebases. nanoversion eliminates contention with **per-ref land combining** (enabled by default via `--land-combiner on`) while keeping refs protected purely by compare-and-swap so multiple servers over one store stay safe without coordination:

1. **Parallel prepare (`Repo::land_prepare`):** On the caller's worker thread, resolve the candidate against the current ref head (three-way per path + diff3 line merge) without writing to the store. Conflicts (`409 Conflict`) and no-ops (`409 AlreadyPresent`) finish immediately without entering the lane.
2. **Per-ref lane & batching (`Combiner` + `Repo::land_round`):** Each ref gets one lane thread with a bounded mailbox (`mailbox_lands_max = 4,096`, `lanes_max = 1,024`). The lane drains up to `land_batch_max` (512) prepared candidates, reads the ref head once, checks `LandLog` (up to 1,024 recent heads) for path overlap, reuses disjoint candidates as-is, and stacks them into a chain `cs_1 -> cs_2 -> ... -> cs_k`. Overlapping candidates defer to the next round; conflicting ones are refused individually.
3. **Single union tree rewrite & one CAS:** The top of the stack gets its root tree from **one** rewrite of the head's root tree with the union of the stack's changes, served through the lane's two-generation `TreeCache` (65,536 entries) and object overlay cache (65,536 objects). One `RefStore::compare_and_swap` advances the ref from `head` to `top`, replying to every caller with its own landed changeset and previous head.
4. **Off-lane history derivation:** The round hands a `HistoryJob` to a dedicated history worker thread (bounded by `history_jobs_max = 64`) to rewrite the history tree in order. Intermediate trees and pending history derive lazily if queried before the job finishes.

<!-- raw -->
<div class="nv-timeline">
  <div class="nv-timeline-head">
    <strong>Batched land round on <span class="nv-ref-badge">main</span></strong>
    <span class="nv-cs-gen">128 concurrent agents · 1 union root rewrite · 1 CAS · 0 Contended</span>
  </div>
  <div class="nv-timeline-steps">
    <div class="nv-timeline-step" data-status="rebase">
      <span class="nv-timeline-time">parallel</span>
      <span class="nv-timeline-actor">workers 1..64</span>
      <span><code>Repo::land_prepare</code> resolves each candidate against head; conflicts return <code>409</code> immediately</span>
    </div>
    <div class="nv-timeline-step" data-status="landed">
      <span class="nv-timeline-time">lane round</span>
      <span class="nv-timeline-actor">land_round</span>
      <span>drains disjoint candidates from mailbox; stacks <code>cs_1 -> ... -> cs_k</code>; rewrites root tree once via <code>TreeCache</code></span>
    </div>
    <div class="nv-timeline-step" data-status="cas">
      <span class="nv-timeline-time">commit</span>
      <span class="nv-timeline-actor">RefStore CAS</span>
      <span>single <code>CAS(main, head, cs_k)</code> advances the whole stack; every caller gets <code>(cs_i, prev_i)</code></span>
    </div>
    <div class="nv-timeline-step" data-status="rebase">
      <span class="nv-timeline-time">async</span>
      <span class="nv-timeline-actor">history thread</span>
      <span><code>Repo::derive_history</code> rewrites the union history tree off the critical path</span>
    </div>
  </div>
</div>
<!-- /raw -->

## Object frames, dictionaries & tree deltas

Every object is addressed by the SHA-256 of its **uncompressed** bytes, but stored and served as a self-contained **frame** (`core::frame`, magic byte `0xF7`):

- **In-tree codec:** LZ77 over hash chains (`core::lz`: matches 4–65,539 B, distances up to 1 MiB) + canonical Huffman codes limited to 12 bits (`core::huffman`) over blocks up to 128 KiB. Objects under `compress_bytes_min` (128 B) and derived records are framed raw. Decoders reject frames whose declared raw length exceeds the caller's bound before allocating.
- **Trained dictionary:** `FramedStore` samples blobs, trees, and metadata up to `train_sample_bytes` (2 MiB), trains a 64 KiB dictionary (`core::dictionary`) with two Huffman table sets (text and structured), stores it under `Derived(200)`, and pins its hash at ref `nv/dictionary` via CAS so every server adopts the first trained dictionary.
- **Tree deltas:** Rewritten trees are stored as deltas against their base tree up to `delta_depth_max` (16). Deltas are **never** sent on the wire: `get_frame` serves a self-contained frame so caches and clients decode without chasing delta chains.

## Want-only fetch & identical-RPC tiers

Clients never announce what they have. Starting from `GET /v1/ref/{ref}` and `GET /v1/root-tree/{hash}`, `nv` walks trees level by level (skipping directories outside `--sparse`), batch-fetching missing trees and blobs via `POST /v1/frames`, fetching the dictionary once as `(Derived(200), id)`, decoding, and verifying SHA-256.

`nv-server daemon` (per-node append-only segment files `DIR/NNNN.seg`, CRC-32 checked, single-`pread` hits, whole-segment LRU eviction), `nv-server cache` (regional memory LRU), and `nv-server serve` (authoritative) all serve identical frame and object RPCs, coalescing concurrent in-flight misses into one upstream request. On Cloudflare Workers, Cloudflare's **Cache API** acts as the global CDN tier directly in front of R2.

## Refs & the deterministic simulator

Refs are the only mutable state (`main`, `deploy/<env>`, `nv/dictionary`), moved solely via `RefStore::compare_and_swap`.

`bin/nanoversion-sim` replaces unit tests with deterministic seeded simulation (`xoshiro256**` + `FaultStore`) covering core ops, batched land combining, `FramedStore` compression/deltas/segments, the `wasm32` step machine, and multi-handle sharded `log:` stores. Every seed runs twice to prove bitwise determinism across **12 invariants** and catches all **24 planted canaries**. See [Contributing](/contributing/).
