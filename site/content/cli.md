---
title: CLI Reference
eyebrow: 04 · Reference
lead: Complete command, flag, environment variable, and wire-format reference for nv (client) and nv-server (authoritative server, regional cache, and per-node daemon), verified directly from bin/nv and bin/nv-server.
slug: cli
---

## `nv` client commands

Exit codes for `nv`: `0` on success, `1` on runtime/refusal/conflict/IO error, `2` on usage or argument error. Author identity for commits and writes is read from `NV_AUTHOR`, falling back to `USER`, then `"nv"`.

### `nv clone`

```text title="Syntax"
nv clone URL DIR [--sparse dir1,dir2] [--ref main] [--objects TIER_URL] [--cache-bytes-max N]
```

Creates a working copy in `DIR` (must not exist or must be empty) pointing at authoritative server `URL`. Walks trees level by level and fetches only the trees and blobs needed.

| Flag | Default | Description |
| --- | --- | --- |
| `--sparse dir1,dir2` | full repo | Comma-separated directory prefixes to materialize. Leading/trailing slashes are trimmed. |
| `--ref NAME` | `main` | Ref to track and check out. |
| `--objects TIER_URL` | `URL` | Upstream tier (`daemon` or `cache`) for `GET /v1/object` and `POST /v1/objects`. |
| `--cache-bytes-max N` | `268435456` (256 MiB) | Maximum byte budget for the local `.nv/cache` directory. |

### `nv status`

```text title="Syntax"
nv status
```

Scans the working copy (within `sparse` prefixes when configured), checking file kind, size, and `mtime_ns` against `.nv/index` before hashing changed files. Prints `A <path>`, `M <path>`, or `D <path>`, followed by the count of unlanded committed changesets if any are pending.

### `nv diff`

```text title="Syntax"
nv diff
```

Prints a unified-style diff of local working-copy edits against the tracked blobs in `.nv/index`, fetching base blobs through the configured object tier if not in `.nv/cache`.

### `nv commit`

```text title="Syntax"
nv commit -m MSG
```

Uploads blobs for added/modified files via `POST /v1/blob`, submits a `Changeset` via `POST /v1/commit` whose parent is the current local head (last pending changeset, or base), records the new changeset ID in `.nv/state` (`pending`), updates `.nv/index`, and prints the 64-char hex changeset ID. Requires `-m MSG` and at least one local change.

### `nv land`

```text title="Syntax"
nv land [--ref REF]
```

Lands every pending changeset in order via `POST /v1/land/{ref}/{changeset}`.

- If the server returns `Landed`, prints `landed <id> on <ref> (rebased <bool>, attempts <n>)`.
- If the server returns `Refusal::AlreadyPresent { onto }`, prints `<id> already present upstream at <onto>` and advances to `onto`.
- When landing onto the clone's tracked ref, fetches `diff(head, landed)` and applies incoming changes to the working copy. If local uncommitted edits overlap incoming paths, the land has already succeeded on the server; `nv` exits `1` naming the conflicting paths so you can resolve them and run `nv sync`.
- Passing `--ref REF` for a different ref lands there without mutating the working copy.

### `nv sync`

```text title="Syntax"
nv sync
```

Advances a clean working copy (zero pending unlanded changesets) to the current head of the tracked ref using `GET /v1/diff/{base}/{target}` and applying only the delta. Refuses with exit code `1` and lists overlapping paths if uncommitted local edits collide with incoming changes.

### `nv log`

```text title="Syntax"
nv log PATH [--limit N]
```

Queries `GET /v1/history/{head}/{path}?limit=N` (default `N = 50`), batch-fetches the changeset objects, and prints `<12-hex>  <time_ms>  <author>  <summary>` newest first.

### `nv blame`

```text title="Syntax"
nv blame PATH
```

Reads the file at the current head via `GET /v1/file/{head}/{path}` and its line-owner ranges via `GET /v1/blame/{head}/{path}`, printing `<12-hex> <line_no> <line>`.

### `nv cat`

```text title="Syntax"
nv cat REV PATH
```

Prints the raw bytes of `PATH` at `REV` to stdout. `REV` may be a 64-character hex changeset hash, `.` for the working copy's current head, or a ref name (such as `main`).

### `nv write`

```text title="Syntax"
nv write [--server URL] [--ref main] [--parent REV] [--no-land] -m MSG < edits
```

Commits and optionally lands edits read from stdin with **no local working copy required** (if `--server` is omitted, reads server and ref from the enclosing `.nv/state`).

| Flag | Default | Description |
| --- | --- | --- |
| `--server URL` | from `.nv/state` | Authoritative `nv-server serve` base URL. |
| `--ref NAME` | `main` (or state) | Target ref to resolve parent from and land onto. |
| `--parent REV` | head of `--ref` | Explicit parent revision (hex hash, ref name, or `.`). |
| `--no-land` | off | Create the changeset only; do not move `--ref`. |
| `-m MSG` | required | Changeset commit message. |

**Stdin edit format:**

```text title="nv write stdin protocol"
put PATH LENGTH [file|exec|link]
<exact LENGTH raw bytes>

delete PATH
```

Kind defaults to `file` when omitted. `LENGTH` is bounded by the server's `blob_bytes_max`.

### Working copy layout (`.nv/`)

- `.nv/state` — plain text key-value lines: `server`, `objects`, `ref`, optional `base`, zero or more `pending`, zero or more `sparse`, and `cache-bytes-max`.
- `.nv/index` — sorted lines of `<blob_hex> <file|exec|link> <bytes> <mtime_ns> <path>`.
- `.nv/cache/{namespace}/{hex}` — local bounded object cache verified against SHA-256 on read.

## `nv-server` commands

Exit code is `2` on invalid flags or startup failure.

### `nv-server serve`

```text title="Syntax"
nv-server serve --listen ADDR --store URL [--workers N]
```

Runs an authoritative stateless server implementing all object, query, and mutation endpoints in `crates/protocol`, plus `GET /v1/stats`.

| Flag | Default | Description |
| --- | --- | --- |
| `--listen ADDR` | required | Socket address to bind, e.g. `127.0.0.1:7400` or `0.0.0.0:7400`. |
| `--store URL` | required | `memory`, `dir:PATH`, `log:PATH`, `shards:URL|URL|...`, `s3://HOST[:PORT]/BUCKET[?region=&prefix=]`, or `postgres://HOST[:PORT]/DB`. |
| `--workers N` | `64` | Fixed HTTP worker thread pool size (`>= 1`). |

Credential environment variables read by `serve` (override URL userinfo when non-empty): `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `PGUSER`, `PGPASSWORD`.

### `nv-server cache`

```text title="Syntax"
nv-server cache --listen ADDR --upstream URL --bytes-max N [--workers N]
```

Runs a regional in-memory LRU object cache tier. Serves only `GET /v1/object/...`, `POST /v1/objects`, `GET /v1/health`, and `GET /v1/stats`. Coalesces concurrent misses for the same `(namespace, hash)` into one batched upstream request.

### `nv-server daemon`

```text title="Syntax"
nv-server daemon --listen ADDR --upstream URL --dir PATH --bytes-max N [--workers N]
```

Runs a per-node on-disk LRU object cache tier storing objects under `PATH` and rebuilding its index automatically on restart. Serves the exact same endpoints as `cache`.

### Tier `GET /v1/stats` counters

`GET /v1/stats` returns plain-text `key value` lines:

| Counter | Emitted by | Meaning |
| --- | --- | --- |
| `hits` | `cache`, `daemon` | Object lookups served from local cache. |
| `misses` | `cache`, `daemon` | Distinct objects fetched from upstream. |
| `coalesced` | `cache`, `daemon` | Concurrent in-flight misses merged onto an active leader fetch. |
| `served_objects` / `served_bytes` | all roles | Total objects and bytes served to downstream clients. |
| `upstream_objects` / `upstream_bytes` | `cache`, `daemon` | Objects and bytes fetched from upstream. |
| `cached_objects` / `cached_bytes` / `bytes_max` / `evictions` | `cache`, `daemon` | Current cache occupancy, configured cap, and LRU evictions. |
