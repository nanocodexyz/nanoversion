---
title: CLI Reference
eyebrow: 04 · Reference
lead: Complete command, flag, environment variable, and stats reference for nv, nv-server, and nanoversion-bench, verified directly from bin/nv, bin/nv-server, and bin/nanoversion-bench.
slug: cli
---

## `nv` client commands

Exit codes: `0` on success, `1` on runtime/refusal/conflict/IO error, `2` on usage error. Author defaults from `NV_AUTHOR`, then `USER`, then `"nv"`. Base URLs may include a repository path prefix (such as `http://host/{repo}` for Cloudflare Workers).

### `nv clone`

```text title="Syntax"
nv clone URL DIR [--sparse dir1,dir2] [--ref main] [--objects TIER_URL] [--cache-bytes-max N]
```

Creates a working copy in `DIR` (must not exist or must be empty). Walks trees level by level, fetches compressed frames via `POST /v1/frames`, verifies SHA-256 after unframing, and reports wire frame bytes transferred.

| Flag | Default | Description |
| --- | --- | --- |
| `--sparse dir1,dir2` | full repo | Comma-separated directory prefixes to materialize. |
| `--ref NAME` | `main` | Ref to track and check out. |
| `--objects TIER_URL` | `URL` | Upstream object/frame tier (`daemon` or `cache`). |
| `--cache-bytes-max N` | `268435456` (256 MiB) | Max byte budget for local `.nv/cache`. |

### `nv status`, `nv diff`, `nv commit`, `nv land`, `nv sync`

| Command | Syntax | Behavior |
| --- | --- | --- |
| `status` | `nv status` | Checks size, `mtime_ns`, and kind against `.nv/index` before hashing; prints `A`/`M`/`D <path>` and pending count. |
| `diff` | `nv diff` | Prints unified-style diff against tracked blobs, fetching base frames if not cached locally. |
| `commit` | `nv commit -m MSG` | Uploads blobs via `POST /v1/blob`, commits via `POST /v1/commit`, appends ID to `.nv/state` pending list, prints 64-hex ID. |
| `land` | `nv land [--ref REF]` | Lands each pending changeset via `POST /v1/land/{ref}/{id}` (treats `AlreadyPresent` as landed at `onto`). Updates working copy from `diff(head, landed)` when landing to the tracked ref. |
| `sync` | `nv sync` | Advances a clean working copy (no pending commits) to the tracked ref head via `GET /v1/diff/{base}/{target}`; refuses on overlapping local edits. |

### `nv log`, `nv blame`, `nv cat`, `nv write`

| Command | Syntax | Behavior |
| --- | --- | --- |
| `log` | `nv log PATH [--limit N]` | Queries `GET /v1/history/{head}/{path}?limit=N` (default `50`) and prints `<12-hex> <time_ms> <author> <summary>`. |
| `blame` | `nv blame PATH` | Queries `GET /v1/file` + `GET /v1/blame` and prints `<12-hex> <line_no> <line>`. |
| `cat` | `nv cat REV PATH` | Prints raw file bytes at `REV` (64-hex hash, `.` for working copy head, or ref name). |
| `write` | `nv write [--server URL] [--ref main] [--parent REV] [--no-land] -m MSG < edits` | Checkout-free commit + optional land via `POST /v1/write`. Stdin lines: `put PATH LENGTH [file|exec|link]` + newline + exact `LENGTH` bytes + optional newline, or `delete PATH`. |

## `nv-server` commands

Exit code is `2` on invalid flags or startup failure.

### `nv-server serve`

```text title="Syntax"
nv-server serve --listen ADDR --store URL
  [--workers N] [--sync-writes 1|0] [--log-index-entries-max N]
  [--land-combiner on|off] [--land-mailbox N] [--compress on|off]
```

Runs an authoritative stateless server wrapped in `FramedStore` over any store backend.

| Flag | Default | Description |
| --- | --- | --- |
| `--listen ADDR` | required | Socket address to bind (e.g. `127.0.0.1:7400`). |
| `--store URL` | required | `memory`, `dir:PATH`, `log:PATH`, `shards:URL|URL|...`, `s3://HOST/BUCKET`, or `postgres://HOST/DB`. |
| `--workers N` | `64` | Fixed HTTP worker thread pool size (`>= 1`). |
| `--sync-writes 1|0` | `1` (on) | When `1`, `log:` fsyncs the segment before moving a ref and fsyncs the ref before returning success. |
| `--log-index-entries-max N` | `134217728` (`1 << 27`) | Maximum 16-byte slots in `LogStore`'s open-addressing in-memory index. |
| `--land-combiner on|off` | `on` | Enable per-ref land combining lanes (`Combiner` + `Repo::land_round`). |
| `--land-mailbox N` | `4096` | Max queued prepared lands per ref lane before `413 Full` (`>= 1`). |
| `--compress on|off` | `on` | Enable LZ77 + Huffman frame compression, dictionary training, and tree deltas; `off` stores raw frames and skips dictionary training. |

Credential environment variables (override URL userinfo when non-empty): `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `PGUSER`, `PGPASSWORD`.

### `nv-server cache`

```text title="Syntax"
nv-server cache --listen ADDR --upstream URL --bytes-max N [--verify on|off] [--workers N]
```

Regional in-memory LRU tier serving `GET /v1/frame/...`, `POST /v1/frames`, `GET /v1/object/...`, `POST /v1/objects`, `GET /v1/health`, and `GET /v1/stats`. Coalesces concurrent misses for the same key.

| Flag | Default | Description |
| --- | --- | --- |
| `--listen ADDR` | required | Bind address. |
| `--upstream URL` | required | Upstream `serve` or parent `cache` base URL. |
| `--bytes-max N` | required | Max in-memory cached bytes (positive). |
| `--verify on|off` | `on` | Decode and SHA-256 verify frames once on miss before inserting into cache. |
| `--workers N` | `64` | Fixed HTTP worker thread pool size. |

### `nv-server daemon`

```text title="Syntax"
nv-server daemon --listen ADDR --upstream URL --dir PATH --bytes-max N [--segment-bytes-max N] [--verify on|off] [--workers N]
```

Per-node on-disk LRU tier storing opaque frames in append-only segment files (`DIR/NNNN.seg`) with CRC-32 record checksums, an in-memory offset index (single-`pread` hits), whole-segment LRU eviction, and automatic torn-tail truncation on restart.

| Flag | Default | Description |
| --- | --- | --- |
| `--dir PATH` | required | Directory holding `NNNN.seg` segment files. |
| `--bytes-max N` | required | Total disk cache byte budget across all segments. |
| `--segment-bytes-max N` | `67108864` (64 MiB) | Byte threshold before rolling to a new segment file. |
| `--verify on|off` | `off` | Off by default on `daemon` because upstream `cache` verifies on miss and `nv` verifies every frame on arrival; set `on` to re-verify at the node. |
| `--workers N` | `64` | Fixed HTTP worker thread pool size. |

### `GET /v1/stats` counters

| Counter | Emitted by | Meaning |
| --- | --- | --- |
| `hits`, `misses`, `coalesced` | `cache`, `daemon` | Local hits, upstream misses, and coalesced in-flight requests. |
| `served_objects`, `served_bytes` | all native roles | Total objects/frames and bytes served downstream. |
| `upstream_objects`, `upstream_bytes` | `cache`, `daemon` | Total frames and bytes fetched from upstream. |
| `cached_objects`, `cached_bytes`, `bytes_max`, `evictions` | `cache`, `daemon` | Current occupancy, cap, and evictions. |
| `store_objects`, `store_index_bytes`, `store_segments`, `store_refreshes` | `serve` | Backing `LogStore` / `ShardedStore` index size, segments, and peer refreshes. |
| `repo_*`, `edge_*` | Cloudflare Workers | Durable Object batches, rounds, cache, and Worker isolate / CDN hit counters. |

## `nanoversion-bench` flags

```text title="Syntax"
nanoversion-bench [--markdown] [--framed]
  [--sections lands,rebase,cost,checkout,agents,scale,fleet,fanout]
  [--files 100000] [--history 10000] [--sizes 10000,100000] [--land-combiner on|off]
  [--scale-files 1000000] [--scale-history 100000] [--scale-store log:WORK/scale-repo]
  [--scale-checkpoints 1000,10000,100000] [--fleet-servers 1,2,4] [--fleet-agents 128,1024]
  [--fanout-daemons 32,100] [--fanout-rounds 4]
```

Default sections run `lands,rebase,cost,checkout,agents`. Opt into `scale`, `fleet`, and `fanout` via `--sections`.
