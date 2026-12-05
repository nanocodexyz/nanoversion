---
title: Stores
eyebrow: 06 · Reference
lead: Any backend implementing immutable ObjectStore puts and atomic RefStore compare-and-swap can host nanoversion—wrapped by FramedStore for LZ77 + Huffman compression, trained dictionaries, and tree deltas.
slug: stores
---

## URL schemes & credentials

`nanoversion_stores::open(url, &credentials, config)` parses a store URL and returns an `AnyStore` enum implementing `ObjectStore + RefStore`. Explicit `Credentials` (from environment variables in `nv-server serve`) override credentials in the URL. `Debug` output redacts secrets as `<redacted>`, and errors never carry secret values.

| Scheme | Example URL | Env overrides | Notes |
| --- | --- | --- | --- |
| `memory` | `memory` | none | 64-shard `RwLock` hash maps in process; ephemeral, for tests and benchmarks |
| `log:` | `log:/var/lib/nv/log` | none | Append-only per-process segments + 16 B/slot open-addressing index + lockless-read / `flock`-write refs; supports N servers on one store |
| `shards:` | `shards:log:/d0|log:/d1` | per shard | Spreads objects across 1..=256 backends by 2-byte key prefix; refs live on shard 0 |
| `dir:` | `dir:/var/lib/nv/repo` | none | Atomic temp file + `fsync` + hard-link; `O_EXCL` lock file for ref CAS |
| `s3://` | `s3://host:9000/bucket?region=us-east-1&prefix=prod` | `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` | Path-style SigV4 over `nanoversion-http`; plain HTTP only |
| `postgres://` | `postgres://host:5432/nv` or `postgres:///nv?host=/var/run/postgresql` | `PGUSER`, `PGPASSWORD` | Wire protocol v3 over TCP or Unix socket; trust, cleartext, or SCRAM-SHA-256 |
| Cloudflare | Workers + R2 + Durable Objects | Worker bindings | R2 holds `{repo}/{namespace}/{hex}`; SQLite-backed `RepoObject` DO holds refs & combines lands (see [Cloudflare Workers](/workers/)) |

## Compression wrapper (`FramedStore`)

`nv-server serve` wraps every backing store in `nanoversion_core::FramedStore` (unless `--compress off` is passed, which stores raw frames and skips dictionary training):

- **In-tree codec:** LZ77 over hash chains (matches 4–65,539 B, distances up to 1 MiB) + 12-bit canonical Huffman over 128 KiB blocks. Derived records and objects under `compress_bytes_min` (128 B) are stored as raw frames without invoking the codec.
- **Trained dictionary:** Samples up to `train_sample_bytes` (2 MiB) across blobs, trees, and other objects, trains a 64 KiB dictionary + two Huffman table sets once blob and tree samples fill, stores it under `Derived(200)`, and pins its hash in ref `nv/dictionary` via CAS so every server sharing the store adopts it.
- **Tree deltas:** Rewritten directory trees use `ObjectStore::put_delta`, storing only the delta stream against the base tree up to `delta_depth_max` (16). A 16-shard decoded LRU cache (`decoded_cache_bytes_max` = 64 MiB) keeps recent trees hot. Deltas are never sent over HTTP—`get_frame` rebuilds a self-contained frame.
- **Cross-server determinism:** If two servers frame the same immutable object differently (e.g., before vs after dictionary training) and the backend returns `StoreError::Corrupt`, `FramedStore` decodes the existing frame and succeeds if the raw bytes match.

| `FramedConfig::standard()` | Default | Purpose |
| --- | --- | --- |
| `object_bytes_max` | `128 MiB` | Hard cap on decoded object size before allocating |
| `chain_steps` | `4` | LZ77 hash-chain candidates checked per position |
| `delta_depth_max` | `16` | Max tree delta chain depth before storing a whole tree |
| `delta_base_bytes_max` | `1 MiB` | Max base tree size eligible for delta encoding |
| `decoded_cache_bytes_max` | `64 MiB` | Bounded 16-shard decoded object cache |
| `train_sample_bytes` | `2 MiB` | Sample budget for training `Derived(200)` dictionary |
| `dictionary_content_bytes_max` | `64 KiB` | Max dictionary content window |
| `compress` / `compress_bytes_min` | `true` / `128 B` | Toggle codec and minimum payload size to compress |

## Log & Sharded stores (`log:`, `shards:`)

Built for repositories of tens of millions of objects (measured at 10,000,000 files, 1,002,200 changesets, 56.6M objects, 60.9 GiB on disk, 2.0 GiB index in memory):

- **Segments (`log:/path`):** Each serving process appends records (namespace, key, length, bytes, 64-bit checksum) to its own `ROOT/segments/{instance}-{sequence}.log`. An open-addressing in-memory index maps an 8-byte tag of `(namespace, key)` to `(segment, offset, length)` in 16 bytes per slot (bounded by `log_index_entries_max`); gets execute one `pread` and verify the full key.
- **Sealing & recovery:** Segments roll at `log_segment_bytes_max` (default 1 GiB) and seal with `{name}.index`, so reopening loads sealed index files and scans only unsealed tails.
- **Multi-server sharing:** On a miss, `get` rescans the segment directory and peer unsealed tails so N `nv-server` processes can share one `log:` directory.
- **Lockless ref reads & durable CAS:** Refs are 40-byte files (32-byte hash + 8-byte checksum) under `ROOT/refs/`. Reads are lockless (a torn read fails checksum and retries); CAS takes an exclusive `flock`. With `sync_writes: true` (`--sync-writes 1`), CAS first fsyncs this process's segment (concurrent callers share one fsync), writes the ref under the lock, releases the lock, and fsyncs the ref before returning success.
- **Sharding (`shards:URL|URL|...`):** Spreads objects across up to `SHARDS_MAX` (256) backends by contiguous two-byte key prefix ranges, keeping refs on shard 0. Each shard owns its own writer and index lock.

## Directory store (`dir:`)

- **Objects:** Stored at `ROOT/{namespace}/{hex[0..2]}/{hex}` via temp file, `sync_all()`, hard-link into place (never overwrites), and parent-directory fsync. Duplicate puts verify byte equality and return `StoreError::Corrupt` on mismatch.
- **Refs:** Stored at `ROOT/refs/{percent-escaped-name}`. CAS acquires an `O_EXCL` lock in `ROOT/locks`, reads, writes a temp file, and renames over the ref. A lock held past `ref_lock_wait_ms` (default 5,000 ms) returns `StoreError::Timeout` and is never broken silently.

## S3-compatible store (`s3://`)

- **Signing & transport:** Path-style requests signed with AWS SigV4 (`crates/stores/src/sigv4.rs`) over `nanoversion-http`. Default port `80`, default region `us-east-1`.
- **Objects & refs:** Objects at `{prefix}/{namespace}/{hex}` written with `PUT` + `If-None-Match: *` (verifying bytes on 412/409). Refs at `{prefix}/refs/{name}` as 32 raw bytes, created with `If-None-Match: *` and updated via `If-Match` on ETag (412/409 = lost CAS). `list_refs` pages `ListObjectsV2`.
- **TLS:** Plain HTTP only (std only); terminate TLS in a sidecar proxy or use a private network.

## Postgres store (`postgres://`)

- **Schema:** Idempotently creates `nv_object(namespace, key, bytes)` and `nv_ref(name, hash)` on open (retrying DDL race codes `23505`/`42P07`).
- **Wire & auth:** Native Postgres wire protocol v3 over TCP (default port 5432) or Unix socket (`/var/run/postgresql`), pipelining `Parse`/`Bind`/`Execute`/`Sync` with binary `bytea` params. Supports `trust`, `cleartext`, and `SCRAM-SHA-256` (`md5` and TLS `sslmode != disable` return typed `Unsupported`).
- **Atomicity & pooling:** Object put uses `INSERT ... ON CONFLICT DO NOTHING`; ref CAS uses conditional `UPDATE ... WHERE hash = expected` checked via `CommandComplete` row count. Bounded `Mutex + Condvar` pool (`pool_connections_max = 16`).

## `stores::Config` defaults

| Bound | Default | Applies to |
| --- | --- | --- |
| `object_bytes_max` | `64 MiB` | Max object payload accepted by store backends |
| `ref_name_bytes_max` | `200` | Max ref name byte length in store backends |
| `refs_listed_max` | `10,000` | Max refs returned by `list_refs` before typed error |
| `ref_lock_wait_ms` / `poll_ms` | `5,000 ms` / `1 ms` | `dir:` `O_EXCL` lock wait cap and poll interval |
| `io_timeout_ms` | `30,000 ms` | Socket read/write timeout for S3 and Postgres |
| `pool_connections_max` / `wait_ms` | `16` / `5,000 ms` | Postgres pool size and wait bound |
| `message_bytes_max` | `128 MiB` | Max Postgres wire message frame |
| `scram_iterations_max` | `1,000,000` | Upper bound on SCRAM-SHA-256 PBKDF2 iterations |
| `log_segment_bytes_max` | `1 GiB` | `LogStore` segment roll threshold before sealing `.index` |
| `log_index_entries_max` | `134,217,728` | Max 16-byte slots in `LogStore` open-addressing index |
| `sync_writes` | `true` | Fsync segment before ref CAS in `LogStore` |
