---
title: Architecture
eyebrow: 07 · Internals
lead: System diagrams for the identical-RPC checkout tier chain, lock-free server-side land loop, and immutable + derived data model, plus workspace crate boundaries.
slug: architecture
---

## The tier chain

Clients never negotiate have/want commit graphs. Every object read asks for an immutable `(namespace, hash)` through a strict tier hierarchy that isolates failure domains: per-node `daemon` -> regional `cache` -> stateless authoritative `serve` -> backing store. Mutations and metadata queries bypass the caches and go directly to any `serve` instance.

```diagram tier-chain
```

- **Identical RPC surface:** `serve_objects` in `crates/protocol/src/source.rs` powers `GET /v1/object/{ns}/{hash}` and `POST /v1/objects` across all three roles, so clients never need to know how many cache hops sit upstream.
- **Request coalescing:** Both `cache` and `daemon` track in-flight keys in a leader/follower table (`Tier::claim`). If 64 workers on a node request the same tree or blob simultaneously on a cold cache, only one leader fetches it upstream and wakes the 63 waiters.
- **End-to-end integrity:** `verify()` checks SHA-256 against the requested key for `Blob`, `Tree`, and `Changeset` objects at the boundary. Derived objects are deterministic functions keyed by changeset ID.

## The land path

There is no global repository lock and no serialized merge queue in the core protocol. Agents commit against whatever base they hold and submit to `POST /v1/land/{ref}/{changeset}`.

```diagram land-path
```

- **Stale bases are normal:** Rebasing a 3-file change over 10,000 unrelated landed changes takes 137 µs over HTTP because `Repo::rebase` touches only the paths listed in the changeset, never the intervening history.
- **Three-way line merge:** Text files edited on disjoint lines merge automatically via diff3 (regions requiring more than ~8,192 line edits are conservatively treated as unmatched and surfaced as a conflict).
- **Idempotency under faults:** If a CAS timeout leaves the swap outcome unknown, a subsequent retry checks whether the changeset (or an identical effect) is already upstream and returns `AlreadyPresent { onto }` rather than duplicating history.

## The data model

Only two namespaces hold primary truth: `Blob` and `Changeset`. Everything else is a pure deterministic function of them, cached forever under `Tree` and `Derived(1..4)`.

```diagram data-model
```

## Workspace crate map

Every crate in the workspace compiles with Rust `std` only and zero external dependencies.

| Crate / Binary | Path | Responsibility |
| --- | --- | --- |
| `nanoversion-core` | `crates/core` | Pure deterministic domain logic: SHA-256 (with x86 SHA extensions), canonical codec, `Changeset`, Merkle `Tree`, derived root/history/ancestry/blame, diff3, rebase, merge, CAS land, `MemoryStore`, and `Canary` gates. Zero IO, clocks, env, or randomness. |
| `nanoversion-http` | `crates/http` | Bounded HTTP/1.1 client (keep-alive pool, stale-connection retry, chunked decoding, timeouts) and fixed-worker server (bounded accept queue returning 503 when full, 100-continue, typed `HttpError::Full` -> 413). |
| `nanoversion-protocol` | `crates/protocol` | Wire encoders/decoders, `Refusal` HTTP mapping (`x-nv-refusal`), `ObjectSource` trait, shared `serve_objects`, `RepoService`, and `RemoteRepo` client. |
| `nanoversion-stores` | `crates/stores` | URL parser, credential redaction, HMAC/PBKDF2, `DirStore`, `S3Store` (SigV4), and `PostgresStore` (wire v3 + SCRAM-SHA-256). |
| `nv-server` | `bin/nv-server` | Multi-role server binary: `serve`, `cache` (in-memory LRU), and `daemon` (on-disk LRU). |
| `nv` | `bin/nv` | Client CLI: sparse/full clone, stat-accelerated status, diff, commit, land, sync, log, blame, cat, and checkout-free `write`. |
| `nanoversion-sim` | `bin/nanoversion-sim` | Deterministic swarm simulator, `FaultStore`, independent O(n^2) LCS reference model, 7 invariants, and canary runner. |
| `nanoversion-bench` | `bin/nanoversion-bench` | Seeded synthetic monorepo benchmark harness measuring all Scion bar rows head-to-head against git. |

## Core TigerStyle bounds (`Config::standard()`)

Every policy limit lives explicitly in `Config` or a protocol constant; hitting a limit returns `Refusal::Full { bound, value }` (HTTP 413), never a silent truncation.

| Bound | Default | Purpose |
| --- | --- | --- |
| `author_bytes_max` | `256` | Max changeset author UTF-8 bytes |
| `message_bytes_max` | `64 KiB` | Max changeset message UTF-8 bytes |
| `changes_max` | `10,000` | Max path changes per changeset |
| `blob_bytes_max` | `64 MiB` | Max blob size accepted by `Repo::put_blob` |
| `tree_entries_max` | `65,536` | Max entries in a single directory tree |
| `land_attempts_max` | `16` | Max CAS retries before `Refusal::Contended` |
| `merge_lines_max` | `200,000` | Max lines in a 3-way text merge |
| `history_entries_max` | `10,000` | Default max entries returned by `Repo::history` |
