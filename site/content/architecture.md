---
title: Architecture
eyebrow: 08 · Internals
lead: Inline SVG diagrams of the compressed-frame tier chain, per-ref land combining, Cloudflare Workers edge stack, fallback land loop, and data model—plus workspace crates and TigerStyle bounds.
slug: architecture
---

## The tier chain (compressed frames + segment daemon)

Every object read asks for an immutable `(namespace, hash)` as a self-contained frame through a strict failure-isolating hierarchy: per-node segment `daemon` -> regional memory `cache` -> stateless authoritative `serve` -> backing store. Mutations and queries go directly to any `serve` instance.

```diagram tier-chain
```

- **Identical RPC surface:** `serve_objects` in `crates/protocol/src/source.rs` powers `GET /v1/frame/{ns}/{hash}`, `POST /v1/frames`, `GET /v1/object/{ns}/{hash}`, and `POST /v1/objects` across all tiers.
- **Segment-file daemon:** `bin/nv-server/src/segments.rs` appends frames with CRC-32 checksums into `DIR/NNNN.seg` (rolled at `--segment-bytes-max`, default 64 MiB), serves hits in one `pread`, evicts whole segments LRU, and truncates torn tails on restart—cutting cold full-checkout daemon CPU from 3.5 s to 1.6 s and warm full-checkout CPU to 180 ms (below git's 620 ms).
- **Request coalescing:** Both `cache` and `daemon` coalesce concurrent in-flight misses for the same key into a single upstream batch fetch.

## Per-ref land combining

To eliminate CAS contention at 128 to 1,024+ concurrent agents on one hot ref without sacrificing multi-server correctness, `nv-server serve` runs a per-ref `Combiner` lane (enabled by default via `--land-combiner on`):

```diagram land-combining
```

## Edge architecture (Cloudflare Workers)

The same Rust core compiles to `wasm32-unknown-unknown` (`crates/wasm`) and runs on Cloudflare Workers with Cloudflare's Cache API as the CDN tier, R2 as the immutable object store, and one SQLite-backed Durable Object per repository acting as the land combiner. See [Cloudflare Workers](/workers/) for setup and deploy steps.

```diagram edge-workers
```

## Fallback single-candidate land path

When `--land-combiner off` is set—or when landing a two-parent merge changeset—`Repo::land` executes the direct read -> rebase -> compare-and-swap retry loop:

```diagram land-path
```

## The data model

Only `Blob` and `Changeset` hold primary truth. Root trees, history trees, ancestry skip lists, blame, and the trained compression dictionary (`Derived(200)` pinned by `nv/dictionary`) are deterministic immutable objects stored as frames.

```diagram data-model
```

## Workspace crate map

Every Rust crate compiles with `std` only and zero external runtime dependencies.

| Crate / Directory | Path | Responsibility |
| --- | --- | --- |
| `nanoversion-core` | `crates/core` | Pure deterministic domain logic: SHA-256 (with x86 SHA extensions), canonical codec, `Changeset`, Merkle `Tree`, derived root/history/ancestry/blame, diff3, rebase, merge, CAS land, per-ref land combining (`combine`, `cache`), LZ77 + 12-bit Huffman frames + trained dictionary + tree deltas + segment records (`frame`, `lz`, `huffman`, `compress`, `dictionary`, `framed`, `segment`), `MemoryStore`, and 20 `Canary` gates. |
| `nanoversion-http` | `crates/http` | Bounded HTTP/1.1 client (keep-alive pool, stale-connection retry, chunked decoding, timeouts) and fixed-worker server (bounded accept queue returning 503 when full, 100-continue, typed `HttpError::Full` -> 413). |
| `nanoversion-protocol` | `crates/protocol` | Wire encoders/decoders, `Refusal` HTTP mapping, `ObjectSource` + `serve_objects` (raw & frames), `Unframer` dictionary fetcher, per-ref `Combiner`, `RepoService`, and `RemoteRepo`. |
| `nanoversion-stores` | `crates/stores` | URL parser, credential redaction, `LogStore`, `ShardedStore`, `DirStore`, `S3Store` (SigV4), `PostgresStore` (wire v3 + SCRAM-SHA-256), and 4 `StoreCanary` gates. |
| `nanoversion-wasm` | `crates/wasm` | Resumable deterministic `wasm32-unknown-unknown` step machine (`Overlay`, `StepConfig`, batched `/v1/edge/round`, raw ABI). |
| `workers/` | `workers/` | Cloudflare Workers TypeScript host: CDN Cache API object tier, stateless isolates, `RepoObject` Durable Object land combiner, R2 storage, and DO benchmark. |
| `nv-server` | `bin/nv-server` | Multi-role server binary: `serve` (over `FramedStore` + `Combiner`), `cache` (memory LRU), and `daemon` (segment-file LRU). |
| `nv` | `bin/nv` | Client CLI: sparse/full clone over `/v1/frames`, stat-accelerated status, diff, commit, land, sync, log, blame, cat, and checkout-free `write`. |
| `nanoversion-sim` | `bin/nanoversion-sim` | Deterministic swarm simulator, `FaultStore`, reference model, 12 invariants, and 24-canary runner. |
| `nanoversion-bench` | `bin/nanoversion-bench` | Seeded benchmark harness: Scion bar vs git, 10M-file `scale`, multi-server `fleet`, and 100-node `fanout`. |

## Core & Combiner TigerStyle bounds

Every policy limit lives in `Config::standard()` or `CombinerConfig::standard()`; reaching any bound returns `Refusal::Full { bound, value }` (HTTP 413).

| Bound | Default | Purpose |
| --- | --- | --- |
| `author_bytes_max` / `message_bytes_max` | `256 B` / `64 KiB` | Max changeset author and message UTF-8 bytes |
| `changes_max` / `blob_bytes_max` | `10,000` / `64 MiB` | Max path changes per changeset and max blob size |
| `tree_entries_max` / `merge_lines_max` | `65,536` / `200,000` | Max directory entries and max lines in 3-way merge |
| `history_entries_max` / `land_attempts_max` | `10,000` / `16` | Default history query cap and CAS retry cap |
| `land_batch_max` | `512` | Max prepared candidates drained into one `land_round` |
| `land_log_heads_max` / `land_walk_changesets_max` | `1,024` / `256` | Recent heads tracked in `LandLog` and max external-head walkback |
| `land_overlay_objects_max` / `land_tree_cache_entries_max` | `65,536` / `65,536` | Per-lane two-generation object overlay and decoded `TreeCache` caps |
| `lanes_max` / `mailbox_lands_max` / `history_jobs_max` | `1,024` / `4,096` / `64` | `CombinerConfig::standard()` per-server lanes, per-ref mailbox, and async history queue |
