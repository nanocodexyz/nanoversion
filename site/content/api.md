---
title: HTTP API Reference
eyebrow: 05 · Reference
lead: All 23 HTTP/1.1 endpoints in crates/protocol and nv-server (including compressed frame endpoints /v1/frame and /v1/frames), binary wire conventions, frame headers, Limits bounds, and Refusal status mapping.
slug: api
---

## Wire conventions, frame format & bounds

All endpoints live under `/v1/` (or `/{repo}/v1/` on Cloudflare Workers) and use `Content-Type: application/octet-stream` encoded with `nanoversion_core::codec::{Writer, Reader}` (little-endian fixed-width integers, `u32` length-prefixed strings/bytes, raw 32-byte SHA-256 hashes, `0`/`1` option/bool tags).

**URL parameters:**
- `{hash}` — 64 lowercase hex characters (32-byte SHA-256).
- `{namespace}` — `blob`, `changeset`, `tree`, or `derived-<u8>` (`derived-1` root tree, `derived-2` history tree, `derived-3` ancestry, `derived-4` blame, `derived-200` compression dictionary).
- `{ref}` / `{path}` — percent-encoded UTF-8. Ref names allow `[A-Za-z0-9._/-]` up to 255 bytes with no empty, `.`, or `..` segments.

**Self-contained frame wire header (`core::frame`):**
- Byte 0: magic `0xF7`
- Byte 1: flags (bit 0 = compressed, bit 1 = dictionary present, bit 2 = delta base present—always `0` on the wire)
- Varint: uncompressed `raw_bytes` (decoders refuse before allocating if `raw_bytes > bytes_max`)
- Optional 8-byte `DictionaryId` (when bit 1 is set; clients fetch the dictionary once via want `(Derived(200), Dictionary::key(id))`)
- Stream body: raw bytes (if uncompressed) or 128 KiB blocks coded with LZ77 + 12-bit canonical Huffman.

| Limit (`Limits::standard()`) | Value | Bound governs |
| --- | --- | --- |
| `list_entries_max` | `1,000,000` | Max entries in decoded ref, conflict, or list responses |
| `text_bytes_max` | `1 MiB` | Max UTF-8 string length (author, message, error text) |
| `blob_bytes_max` | `128 MiB` | Max blob size on wire (`Config::standard()` caps repo blobs at `64 MiB`) |
| `changes_max` | `1,000,000` | Max changes in a wire changeset/write (`Config::standard()` caps at `10,000`) |
| `tree_entries_max` | `1,000,000` | Max entries in a decoded tree (`Config::standard()` caps at `65,536`) |
| `objects_wants_max` | `4,096` | Max `(namespace, hash)` wants in one `POST /v1/objects` or `POST /v1/frames` |
| `objects_response_bytes_max` | `64 MiB` | Max byte budget per batch response (32 MiB on Workers); client pages the rest |

## Health & observability

```endpoint
id: get-health
method: GET
path: /v1/health
tier: serve · cache · daemon · worker
desc: Liveness probe answered by every server role.
request: Empty body
response: 200 raw bytes "ok"
refusals: 400 Invalid
```

```endpoint
id: get-stats
method: GET
path: /v1/stats
tier: serve · cache · daemon · worker
desc: Plain-text key-value counters: tier hits/misses/coalesced/occupancy on cache & daemon; served counts + store_objects/store_index_bytes/store_segments/store_refreshes on serve; repo_* + edge_* on Workers.
request: Empty body
response: 200 text/plain key-value lines
refusals: 400 Invalid
```

## Frame & object endpoints (identical across tiers)

Served identically by `nv-server serve`, `nv-server cache`, `nv-server daemon`, and Cloudflare Workers. `nv` and cache tiers prefer `POST /v1/frames` so objects travel compressed end-to-end without recompressing.

```endpoint
id: get-frame
method: GET
path: /v1/frame/{namespace}/{hash}
tier: serve · cache · daemon · worker
desc: Fetch one immutable self-contained compressed frame (magic 0xF7, never a delta). Sets Cache-Control: public, max-age=31536000, immutable (cached by Cloudflare Cache API at the edge).
request: Empty body
response: 200 application/octet-stream frame bytes
refusals: 400 Invalid | 404 Missing | 500 Corrupt | 503 Store
```

```endpoint
id: post-frames
method: POST
path: /v1/frames
tier: serve · cache · daemon · worker
desc: Batch-fetch up to objects_wants_max (4,096) self-contained frames in request order, stopping before objects_response_bytes_max (64 MiB). Used by nv and cache tiers; callers page remaining wants.
request: u32 count, followed by count x (namespace_tag, 32-byte hash)
response: u32 answered_count, followed by answered_count x (0 missing | 1 + frame_bytes)
refusals: 400 Invalid | 413 Full (objects_wants_max) | 500 Corrupt | 503 Store
```

```endpoint
id: get-object
method: GET
path: /v1/object/{namespace}/{hash}
tier: serve · cache · daemon · worker
desc: Fetch one immutable object as raw uncompressed bytes. Sets Cache-Control: public, max-age=31536000, immutable.
request: Empty body
response: 200 application/octet-stream raw object bytes
refusals: 400 Invalid | 404 Missing | 500 Corrupt | 503 Store
```

```endpoint
id: post-objects
method: POST
path: /v1/objects
tier: serve · cache · daemon · worker
desc: Batch-fetch up to objects_wants_max (4,096) raw uncompressed objects in request order, paged by objects_response_bytes_max.
request: u32 count, followed by count x (namespace_tag, 32-byte hash)
response: u32 answered_count, followed by answered_count x (0 missing | 1 + raw_bytes)
refusals: 400 Invalid | 413 Full (objects_wants_max) | 500 Corrupt | 503 Store
```

## Read & query endpoints (authoritative)

```endpoint
id: get-changeset
method: GET
path: /v1/changeset/{hash}
tier: serve · worker isolate
desc: Fetch a validated, canonically encoded Changeset by its ID.
request: Empty body
response: Changeset::encode() binary payload (version 1)
refusals: 400 Invalid | 404 Missing | 500 Corrupt | 503 Store
```

```endpoint
id: get-root-tree
method: GET
path: /v1/root-tree/{hash}
tier: serve · worker isolate
desc: Return the root Namespace::Tree hash for a changeset, deriving and caching it lazily if needed.
request: Empty body
response: 32-byte Tree hash
refusals: 400 Invalid | 404 Missing | 500 Corrupt | 503 Store
```

```endpoint
id: get-diff
method: GET
path: /v1/diff/{from}/{to}
tier: serve · worker isolate
desc: Compute the sorted minimal Change list transforming changeset {from} into {to}, skipping equal Merkle subtrees.
request: Empty body
response: encode_changes: u32 count + Change entries (tag 0=Delete, 1=File, 2=Exec, 3=Symlink)
refusals: 400 Invalid | 404 Missing | 500 Corrupt | 503 Store
```

```endpoint
id: get-merge-base
method: GET
path: /v1/merge-base/{a}/{b}
tier: serve · worker isolate
desc: Compute the lowest common ancestor of changesets {a} and {b} using power-of-two ancestry skip lists.
request: Empty body
response: encode_option_hash: 0 (none) or 1 + 32-byte hash
refusals: 400 Invalid | 404 Missing | 500 Corrupt | 503 Store
```

```endpoint
id: get-is-ancestor
method: GET
path: /v1/is-ancestor/{a}/{b}
tier: serve · worker isolate
desc: Return whether changeset {a} is an ancestor of changeset {b} in O(log n) along first-parent history.
request: Empty body
response: encode_bool: single byte 0 (false) or 1 (true)
refusals: 400 Invalid | 404 Missing | 500 Corrupt | 503 Store
```

```endpoint
id: get-ref
method: GET
path: /v1/ref/{ref}
tier: serve · worker DO
desc: Read the current changeset hash pointed to by ref {ref}. Routed to RepoObject Durable Object on Workers.
request: Empty body
response: encode_option_hash: 0 (unset) or 1 + 32-byte hash
refusals: 400 Invalid | 503 Store
```

```endpoint
id: get-refs
method: GET
path: /v1/refs?prefix={prefix}
tier: serve · worker DO
desc: List refs matching optional query parameter prefix in sorted order, bounded by list_entries_max.
request: Empty body (optional query ?prefix=...)
response: encode_refs: u32 count + count x (str name, 32-byte hash)
refusals: 400 Invalid | 413 Full (list_entries_max) | 503 Store
```

```endpoint
id: get-history
method: GET
path: /v1/history/{hash}/{path}?limit={N}
tier: serve · worker isolate
desc: Walk the history tree from changeset {hash} for {path}, returning up to limit changeset IDs newest first (default Config::history_entries_max = 10,000).
request: Empty body (optional query ?limit=N)
response: encode_hashes: u32 count + count x 32-byte hash
refusals: 400 Invalid | 404 Missing | 500 Corrupt | 503 Store
```

```endpoint
id: get-blame
method: GET
path: /v1/blame/{hash}/{path}
tier: serve · worker isolate
desc: Return line-ownership runs for {path} at changeset {hash}, computed lazily from prior blame plus line diffs.
request: Empty body
response: encode_blame: u32 count + count x (u64 start_line, u64 line_count, 32-byte changeset_hash)
refusals: 400 Invalid | 404 Missing | 500 Corrupt | 503 Store
```

```endpoint
id: get-file
method: GET
path: /v1/file/{hash}/{path}
tier: serve · worker isolate
desc: Look up {path} in the root tree of {hash} and return its raw blob bytes if present.
request: Empty body
response: encode_file: 0 (absent) or 1 + raw file bytes
refusals: 400 Invalid | 404 Missing | 500 Corrupt | 503 Store
```

## Mutation endpoints (authoritative)

```endpoint
id: post-blob
method: POST
path: /v1/blob
tier: serve · worker isolate
desc: Store raw file bytes under Namespace::Blob keyed by their SHA-256 hash. Bounded by Config::blob_bytes_max (64 MiB).
request: Raw blob bytes
response: 32-byte SHA-256 blob hash
refusals: 413 Full (blob_bytes_max) | 503 Store
```

```endpoint
id: post-commit
method: POST
path: /v1/commit
tier: serve · worker isolate
desc: Validate parents, blobs, paths, and limits; persist the changeset and its derived root tree, history tree, and ancestry record.
request: Changeset::encode() binary payload
response: 32-byte changeset ID
refusals: 400 Invalid | 404 Missing (blob/parent) | 413 Full (changes_max/text) | 503 Store
```

```endpoint
id: post-rebase
method: POST
path: /v1/rebase/{changeset}/{onto}
tier: serve · worker isolate
desc: Three-way rebase {changeset} onto {onto} on the server in O(changes x depth) without touching any client working copy.
request: Empty body
response: 32-byte rebased changeset ID
refusals: 400 Invalid | 404 Missing | 409 Conflict | 409 AlreadyPresent | 413 Full | 503 Store
```

```endpoint
id: post-merge
method: POST
path: /v1/merge
tier: serve · worker isolate
desc: Create a two-parent merge changeset combining ours and theirs on the server.
request: MergeRequest: (ours: Hash, theirs: Hash, author: str, message: str, time_ms: u64)
response: 32-byte merge changeset ID
refusals: 400 Invalid | 404 Missing | 409 Conflict | 413 Full | 503 Store
```

```endpoint
id: post-land
method: POST
path: /v1/land/{ref}/{changeset}
tier: serve · worker DO
desc: Land {changeset} onto {ref}. With --land-combiner on (default) or on Cloudflare Workers DO, prepares in parallel and batches disjoint candidates behind one CAS; merge changesets or --land-combiner off use Repo::land directly.
request: Empty body
response: encode_land: u8(1) + changeset: Hash + previous: Option<Hash> + rebased: u8 + attempts: u32
refusals: 400 Invalid | 404 Missing | 409 Conflict | 409 AlreadyPresent | 413 Full (mailbox/lanes) | 429 Contended | 503 Store
```

```endpoint
id: post-ref
method: POST
path: /v1/ref/{ref}
tier: serve · worker DO
desc: Direct low-level compare-and-swap on ref {ref} (used for deploy/release refs or nv/dictionary).
request: encode_cas: expected: Option<Hash> + new: Hash
response: encode_bool: 1 if CAS won, 0 if expected did not match
refusals: 400 Invalid | 503 Store
```

```endpoint
id: post-write
method: POST
path: /v1/write
tier: serve · worker DO
desc: Single-round-trip checkout-free write: stores blobs, commits (using lazy commit_for_land when landing through the combiner), and optionally lands on a target ref. Rejects duplicate paths in one request.
request: WriteRequest: (parent: Option<Hash>, author, message, time_ms, edits: [path + Delete|Put(kind, bytes)], land: Option<ref>)
response: WriteResponse: (changeset: Hash, landed: Option<LandOutcome>)
refusals: 400 Invalid | 404 Missing | 409 Conflict | 409 AlreadyPresent | 413 Full | 429 Contended | 503 Store
```

## Refusal mapping

Every domain error crosses the wire with header `x-nv-refusal: 1`, `content-type: application/octet-stream`, an HTTP status code from `status_of`, and a binary body encoded by `encode_refusal`. `RemoteRepo` decodes the response back into a typed `nanoversion_core::Refusal`.

| Wire tag | `Refusal` variant | HTTP status | Encoded payload |
| --- | --- | --- | --- |
| `1` | `Refusal::Store(StoreError)` | `503` | Sub-tag `1` Unavailable(`str`), `2` Timeout(`str`), `3` Corrupt(`namespace, hash`), `4` Protocol(`str`) |
| `2` | `Refusal::Missing { what, key }` | `404` | `str what` + `32-byte hash` |
| `3` | `Refusal::Corrupt { what, key }` | `500` | `str what` + `32-byte hash` |
| `4` | `Refusal::Invalid { what }` | `400` | `str what` |
| `5` | `Refusal::Full { bound, value }` | `413` | `str bound` + `u64 value` (covers wire limits, `mailbox_lands_max`, `lanes_max`, `needs_max`, `rounds_max`, `round_rounds_max`) |
| `6` | `Refusal::Conflict(Conflict)` | `409` | `u32 count` + `count x str path` |
| `7` | `Refusal::Contended { attempts }` | `429` | `u32 attempts` |
| `8` | `Refusal::AlreadyPresent { onto }` | `409` | `32-byte hash onto` |
