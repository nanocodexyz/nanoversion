---
title: Cloudflare Workers
eyebrow: 07 · Edge
lead: Run nanoversion at the edge with zero servers to operate: the same Rust core compiled to wasm32, immutable objects in R2, one SQLite-backed Durable Object per repository as the land combiner, and Cloudflare's Cache API as the global CDN tier.
slug: workers
---

## Edge architecture

`workers/` speaks the exact HTTP protocol of `crates/protocol`, so `nv` clones, commits, rebases, queries history/blame, and lands against a Worker URL unchanged. Multi-repository routing is built in: `/v1/...` addresses repository `default`, and `/{repo}/v1/...` addresses any named repository (`nv clone http://host/{repo} copy` preserves the base path automatically).

```diagram edge-workers
```

- **Global CDN cache tier:** `GET /v1/object/{ns}/{hash}` and `GET /v1/frame/{ns}/{hash}` check Cloudflare's Cache API (`caches.default`) first, then the Worker isolate's in-memory cache (`CACHE_BYTES_MAX` = 32 MiB), then R2, returning `cache-control: public, max-age=31536000, immutable` and an ETag. R2 stores raw objects (the Worker serves raw frames on `/v1/frame` and `/v1/frames`).
- **Stateless Worker isolates:** `commit`, `rebase`, `merge`, `diff`, `history`, `blame`, `file`, `root-tree`, `merge-base`, `is-ancestor`, and `POST /v1/blob` execute in whichever isolate receives the request, flushing new objects to R2 before answering.
- **One Durable Object per repo (`RepoObject`):** `GET /v1/ref`, `GET /v1/refs`, `GET /v1/stats`, `POST /v1/land`, `POST /v1/ref`, and `POST /v1/write` route to `REPOS.idFromName(repo)`. Its `Combiner` queues up to `BATCH_CALLS_MAX` (128) mutation calls and executes them in a single step on internal route `/v1/edge/round` using core's `Repo::land_prepare` + `Repo::land_round`. Every staged ref swap succeeds (0 `Contended`), new objects flush to R2 **before** refs commit in one SQLite storage put, and a failed R2 write answers the whole batch with `503 Store` without moving any ref.
- **Two-pool DO cache:** `REPO_CACHE_BYTES_MAX` (64 MiB) dedicates 75% of its budget to objects <= 1 KiB (changesets, derived pointers, ancestry, small trees) so skip-list lookups are not evicted by large trees.

## Bindings (`workers/wrangler.toml`)

| Binding | Kind | Purpose |
| --- | --- | --- |
| `OBJECTS` | R2 bucket `nanoversion-objects` | Immutable objects stored at `{repo}/{namespace}/{hex}` (identical to S3 layout with repo as prefix) |
| `REPOS` | Durable Object `RepoObject` (SQLite-backed) | Refs stored at `ref/{name}` + in-memory map + per-repo land combiner |
| `CACHE_BYTES_MAX` | Var (`33554432`) | Object cache bound per Worker isolate (32 MiB) |
| `REPO_CACHE_BYTES_MAX` | Var (`67108864`) | Object cache bound per Durable Object (64 MiB) |

Wrangler runs `sh build.sh` automatically before `dev` and `deploy`, compiling `crates/wasm` for `wasm32-unknown-unknown` into `workers/build/nanoversion.wasm`.

## Run locally

```cli title="Start local Workers dev server (local R2 + Durable Object emulation) and test with nv"
$ cd workers
$ npm ci
$ npx wrangler dev --port 8787
$ printf 'put README.md 6\nhello\n\n' | nv write --server http://127.0.0.1:8787 --ref main -m seed
committed ...
ok: landed ... (rebased false, attempts 1)
$ nv clone http://127.0.0.1:8787 copy
cloned main at ...: 1 files, fetched 2 objects (...)
```

Run the full end-to-end Workers verification script from the repository root:

```cli title="End-to-end test against local wrangler dev"
$ ./scripts/e2e-workers.sh
ok: e2e-workers: PASS
```

`scripts/e2e-workers.sh` tests clone, concurrent lands with server-side rebase inside `RepoObject`, a same-line conflict refusal, history and blame, a sparse clone, concurrent agents landing via `nv write`, and `GET /v1/stats` (which combines Durable Object `repo_*` counters and isolate `edge_*` counters).

## Deploy to Cloudflare

```cli title="Create the R2 bucket and deploy the Worker"
$ cd workers
$ npm ci
$ npx wrangler login
$ npx wrangler r2 bucket create nanoversion-objects
$ npx wrangler deploy
```

```callout warning
`nv` speaks plain HTTP only (Rust `std` has no TLS crate). Reach a deployed Worker through a route on a zone that does not force HTTPS, or through a lightweight TLS-terminating proxy on the client side.
```

## Durable Object combiner throughput

Measured with `npm run bench -- AGENTS LANDS` (`workers/bench/lands.ts`), driving the real `Combiner` and `nanoversion.wasm` under Node with an in-memory bucket (measuring the Durable Object's pure compute ceiling per repository). Each agent writes a 2-file change on its previous landed head so every land after the first rebases:

| agents | lands | lands/s | per land | calls per batch | store rounds per batch | refused | objects put per land |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 2,000 | 3,108 | 322 µs | 1 | 0 | 0 | 16 |
| 128 | 20,480 | 594 | 1.7 ms | 128 | 2.0 | 0 | 28.9 |

SHA-256 of the ~19 rewritten trees per land accounts for roughly a third of the time because `wasm32` has no hardware SHA instructions (unlike native x86 SHA extensions). Because one Durable Object is single-threaded, this is the single-ref ceiling at the edge; distinct repositories run in parallel Durable Objects.

## Resumable `wasm32` step machine & Host ABI

`crates/core` compiles for `wasm32-unknown-unknown` unchanged because it reads no clock, thread, disk, or network. Because Cloudflare Workers I/O (R2) is async while wasm execution is synchronous, `crates/wasm` (`nanoversion-wasm`) runs every request as a deterministic step machine over an `Overlay` store:

1. Host calls `nv_step(ptr, len)` with `(u32 round, str method, str target, bytes body)`.
2. Reads already in the host cache return immediately; missing reads record the needed `(namespace, hash)` and abort the step cleanly with outcome `1: Need [(ns, hash), ...]` (verified by the simulator's `Edge` invariant and `step-answers-on-miss` canary—a step never answers after a miss).
3. Round 0 asks for known inputs together (e.g. a land's changeset, a commit's parents and blobs). Derived data keyed by an unflushed changeset put in the current context skips R2 via `object_fresh`.
4. Host fetches all needed keys from R2 in parallel and invokes `nv_step` with `round + 1` until outcome `0: Response(status, headers, body)` is returned.

| `StepConfig::standard()` | Value | Purpose |
| --- | --- | --- |
| `needs_max` | `1,024` | Max R2 keys requested in one round (`413 Full` if exceeded) |
| `rounds_max` | `64` | Max step rounds for a single stateless request |
| `round_rounds_max` | `1,024` | Max step rounds for a batched DO `/v1/edge/round` call |
| `limits.objects_response_bytes_max` | `32 MiB` | Response batch cap inside Workers |

**Raw Host ABI (zero bindings crate):**
- **Exports:** `memory`, `nv_alloc(bytes)`, `nv_free(ptr, bytes)`, `nv_step(ptr, bytes)`, `nv_unavailable(ptr, bytes)`.
- **Imports (module `nv`):** `object_get(ns, key) -> i64` (length, `-1` not fetched, `-2` absent), `object_take(out)`, `object_put(ns, key, ptr, len) -> i32`, `object_fresh(ns, key) -> i32`, `ref_get(name, len, out) -> i32`, `ref_cas(name, len, expected_or_0, new) -> i32`, `ref_list(prefix, len) -> i64`, `ref_take(out)`.
- **Namespace codes:** `1` = blob, `2` = changeset, `3` = tree, `256 + kind` = `Derived(kind)`.
