---
title: Stores
eyebrow: 06 · Reference
lead: Any backend that implements immutable ObjectStore puts and atomic RefStore compare-and-swap can host a nanoversion repository. Zero external dependencies: custom SigV4 and Postgres wire protocol v3 over std.
slug: stores
---

## URL schemes & credentials

`nanoversion_stores::open(url, &credentials, config)` parses a store URL and returns an `AnyStore` enum implementing `ObjectStore + RefStore`. Explicit `Credentials` (from environment variables in `nv-server serve`) override credentials in the URL. `Debug` output redacts secrets as `<redacted>`, and errors never carry secret values.

| Scheme | Example URL | Env overrides | Notes |
| --- | --- | --- | --- |
| `memory` | `memory` | none | 64-shard `RwLock` hash maps in process; ephemeral, used by tests and benchmarks |
| `dir:` | `dir:/var/lib/nv/repo` | none | Atomic temp file + `fsync` + hard-link; `O_EXCL` lock file for ref CAS |
| `log:` | `log:/var/lib/nv/log` | none | Append-only per-process segments + 16 B/slot index + `flock` refs; supports N servers on one store |
| `shards:` | `shards:log:/d0|log:/d1` | per shard | Spreads objects across 1..=256 backends by 2-byte key prefix; refs live on shard 0 |
| `s3://` | `s3://host:9000/bucket?region=us-east-1&prefix=prod` | `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` | Path-style SigV4 over `nanoversion-http`; plain HTTP only |
| `postgres://` | `postgres://host:5432/nv` or `postgres:///nv?host=/var/run/postgresql` | `PGUSER`, `PGPASSWORD` | Wire protocol v3 over TCP or Unix socket; trust, cleartext, or SCRAM-SHA-256 |
| Cloudflare | Workers + R2 + Durable Objects | Worker bindings | Immutable objects in R2; atomic ref CAS in a Durable Object |

A put under an existing key with different bytes always returns `StoreError::Corrupt` (because storage backends are external input).

## Log & Sharded stores (`log:`, `shards:`)

Built for repositories of tens of millions of objects where one file per object costs ~1 ms of fsyncs and a 4 KiB block each:

- **Segments (`log:/path`):** Each serving process appends records (namespace, key, length, bytes, 64-bit checksum) to its own `ROOT/segments/{instance}-{sequence}.log`. An open-addressing in-memory index maps an 8-byte tag of `(namespace, key)` to `(segment, offset, length)` in 16 bytes per slot (bounded by `log_index_entries_max`); gets perform one `pread` and verify the full key.
- **Sealing & recovery:** Segments roll at `log_segment_bytes_max` (default 1 GiB) and seal with `{name}.index`, so reopening loads sealed index files and scans only unsealed tails.
- **Multi-server sharing:** A `get` that misses rescans the segment directory and unsealed peer tails, so any number of `nv-server` processes can share one `log:` store. Refs are 40-byte files (hash + checksum) under `ROOT/refs/` guarded by shared/exclusive `flock`; with `sync_writes: true`, CAS fsyncs the segment before the ref.
- **Sharding (`shards:URL|URL|...`):** Distributes objects across up to `SHARDS_MAX` (256) backing stores by contiguous two-byte key prefix ranges, keeping refs on the first shard. Each shard owns its own writer and index lock.

## Directory store (`dir:`)

- **Objects:** Stored at `ROOT/{namespace}/{hex[0..2]}/{hex}`. Writes go to a temporary file, call `sync_all()`, hard-link into place so a put never overwrites an existing object, and fsync the parent directory. A duplicate put reads the existing file and returns `StoreError::Corrupt` if bytes differ.
- **Refs:** Stored under `ROOT/refs/{percent-escaped-name}`. `compare_and_swap` acquires an `O_EXCL` lock file in `ROOT/locks`, reads the current ref, writes a temp file, and atomically renames it over the ref.
- **Crashed writers:** A lock held longer than `ref_lock_wait_ms` (default 5,000 ms) returns `StoreError::Timeout` and is never broken silently.

## S3-compatible store (`s3://`)

- **Signing & transport:** Path-style requests signed with AWS SigV4 (implemented in `crates/stores/src/sigv4.rs` over `crates/core`'s SHA-256) sent via `nanoversion-http`. Default port is `80`, default region is `us-east-1`.
- **Objects:** Keyed at `{prefix}/{namespace}/{hex}`, written with `PUT` and `If-None-Match: *`. On HTTP `412` or `409`, the store reads the object back and returns `StoreError::Corrupt` if the bytes do not match.
- **Refs:** Stored at `{prefix}/refs/{name}` as 32 raw bytes. Created with `If-None-Match: *` and updated with `If-Match` on the ETag read previously (after confirming the body equals `expected`). HTTP `412` or `409` means the CAS lost.
- **Listing & open:** Opening checks the bucket with `HEAD`. `list_refs` pages `ListObjectsV2` with a minimal XML parser (one `GET` per ref) and enforces `refs_listed_max`.

```callout warning
Because nanoversion uses Rust `std` only with no TLS crate, S3 speaks plain HTTP. Run TLS termination in a local sidecar proxy or communicate over a private network / service mesh.
```

## Postgres store (`postgres://`)

- **Schema:** Automatically created idempotently on open (retrying concurrent DDL race codes `23505` and `42P07`):
  - `nv_object(namespace, key, bytes)`
  - `nv_ref(name, hash)`
- **Wire protocol:** Native Postgres wire protocol v3 over TCP or Unix domain socket (default socket directory `/var/run/postgresql`, default port `5432`). Queries pipeline `Parse` / `Bind` / `Execute` / `Sync` in a single write using binary `bytea` parameters and results.
- **Authentication:** Supports `trust`, `cleartext`, and `SCRAM-SHA-256` (verifying server signature and nonce, bounding iterations by `scram_iterations_max`). `md5` returns `PostgresError::Unsupported`; any `sslmode` other than `disable` returns `AddressError::Unsupported`.
- **Atomicity:** Object put runs `INSERT ... ON CONFLICT DO NOTHING` (verifying equality on conflict). Ref CAS runs a conditional `UPDATE ... WHERE hash = expected` (or conditional insert when `expected` is `None`), determined from the `CommandComplete` row count.
- **Pooling:** Bounded `Mutex + Condvar` pool capped at `pool_connections_max` (default 16) with wait timeout `pool_wait_ms` (default 5,000 ms). Broken connections are dropped cleanly.

## Cloudflare R2 + Durable Objects

Because nanoversion splits every storage operation into two narrow traits—immutable `ObjectStore` puts/gets and linearizable `RefStore::compare_and_swap`—it maps directly onto Cloudflare's serverless primitives:

- **R2** stores immutable `Blob`, `Changeset`, `Tree`, and `Derived` objects with zero egress fees and global caching (matching the `Cache-Control: public, max-age=31536000, immutable` semantics of `GET /v1/object/...`).
- **Durable Objects** provide single-threaded strongly consistent CAS for `RefStore` (one Durable Object per repository or ref group), eliminating multi-round-trip ETag races while keeping Workers stateless across edge PoPs.

## `stores::Config` defaults

| Bound | Default | Applies to |
| --- | --- | --- |
| `object_bytes_max` | `64 MiB` | Max object payload accepted by store backends |
| `ref_name_bytes_max` | `200` | Max ref name byte length in store backends |
| `refs_listed_max` | `10,000` | Max refs returned by `list_refs` before typed error |
| `ref_lock_wait_ms` | `5,000 ms` | Max wait on `dir:` `O_EXCL` lock before `Timeout` |
| `ref_lock_poll_ms` | `1 ms` | Poll interval waiting on `dir:` ref lock |
| `io_timeout_ms` | `30,000 ms` | Socket read/write timeout for S3 and Postgres |
| `pool_connections_max` | `16` | Max pooled Postgres connections |
| `pool_wait_ms` | `5,000 ms` | Max wait for a free Postgres pool slot |
| `message_bytes_max` | `128 MiB` | Max Postgres wire message frame |
| `scram_iterations_max` | `1,000,000` | Upper bound on SCRAM-SHA-256 PBKDF2 iterations |
| `log_segment_bytes_max` | `1 GiB` | Segment roll threshold before sealing `{name}.index` |
| `log_index_entries_max` | `134,217,728` | Max 16-byte slots in `LogStore` open-addressing index |
| `sync_writes` | `true` | Fsync segment before ref CAS in `LogStore` |
