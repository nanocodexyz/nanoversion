# nanoversion on Cloudflare Workers

The nanoversion server at the edge: the same Rust core compiled to wasm32, objects in R2, refs in one Durable Object per repository that also combines lands. It speaks the HTTP protocol of crates/protocol, so `nv` clones, commits and lands against a Worker URL unchanged.

## Layout

- `src/index.ts`: the Worker. Routes `/v1/...` (repository `default`) and `/{repo}/v1/...`. Object reads go Cache API, then the isolate's cache, then R2; ref reads and every ref mutation go to the repository's Durable Object; everything else runs in the isolate.
- `src/repo.ts`: `RepoObject`, the Durable Object: loads the refs and hands calls to its `Combiner`.
- `src/combiner.ts`: queues land, ref and write calls and runs each batch as one round step, then writes objects to R2 and refs to storage.
- `src/steps.ts`: the step loop (call, fetch what it needs from R2, call again), R2 reads and writes.
- `src/engine.ts`: the wasm instance and the host functions it imports.
- `src/serve.ts`: routing, the shared wasm engine and responses.
- `build.sh`: builds `crates/wasm` for wasm32-unknown-unknown into `build/nanoversion.wasm`; wrangler runs it before dev and deploy.

## Bindings (wrangler.toml)

| binding | kind | holds |
| --- | --- | --- |
| `OBJECTS` | R2 bucket `nanoversion-objects` | immutable objects at `{repo}/{namespace}/{hex}`, the S3 store's layout with the repository as prefix |
| `REPOS` | Durable Object class `RepoObject` (SQLite-backed) | refs at `ref/{name}`, one object per repository |
| `CACHE_BYTES_MAX` | var | object cache bound per Worker isolate (32 MiB) |
| `REPO_CACHE_BYTES_MAX` | var | object cache bound per Durable Object (64 MiB) |

## Run locally

```
cd workers
npm ci
npx wrangler dev --port 8787
nv write --server http://127.0.0.1:8787 --ref main -m seed < edits
nv clone http://127.0.0.1:8787 copy
```

`npm run bench -- 128 160` drives the Durable Object's `Combiner` and the wasm under node with an in-memory bucket and prints lands/s, batch sizes, store rounds and objects per land: the compute ceiling of one ref, without the emulator.

`scripts/e2e-workers.sh` builds everything, starts `wrangler dev` with local R2 and Durable Object emulation, and runs clone, concurrent lands with server rebase, a same-line conflict, history and blame, a sparse clone and concurrent agents landing through `nv write`. `/v1/stats` reports the Durable Object's batches, rounds and cache and the isolate's counters.

## Web UI

The Worker also serves a web UI for every repository pushed to it, live as the swarm lands.

- `ui/`: the frontend, its own package (`@pierre/diffs` for code and diffs, `@pierre/trees` for the file tree, `@pierre/words` for READMEs, colors from `@pierre/theme`). `ui/build.sh` bundles it with esbuild into `ui/build/`, which wrangler serves as static assets; `/assets/*` is content-hashed and cached immutable, the first paint loads about 10 KB of gzipped JS and the libraries load when a page needs them.
- `src/ui/api.ts`: the JSON read API under `/api/`, a view over the Worker's own `/v1` protocol. Views keyed by a changeset or object id are cached immutable.
- `src/ui/live.ts`: each repository's Durable Object pushes its lands over a hibernatable WebSocket (`/api/r/{repo}/live`), coalesced to at most one message per 250 ms with the overflow as a count.
- `src/ui/hub.ts`: `HubObject` keeps the repository list and the feed across repositories (`/api/live`).

| page | path |
| --- | --- |
| repositories and live feed | `/` |
| repository home (tree, README) | `/{repo}`, `/{repo}/tree/{ref or id}/{path}` |
| file | `/{repo}/blob/{ref or id}/{path}` |
| blame, file history | `/{repo}/blame/...`, `/{repo}/history/...` |
| changesets on a ref | `/{repo}/commits/{ref}` |
| changeset and its diff | `/{repo}/changeset/{id}` |
| live lands, refs | `/{repo}/activity`, `/{repo}/refs` |

Pages that name a ref follow it: the log prepends new changesets, and an open file or tree reloads when the ref moves. The default repository is `/default`.

## Deploy

```
cd workers
npm ci
npx wrangler login
npx wrangler r2 bucket create nanoversion-objects
npx wrangler deploy
```

`nv` speaks plain HTTP only (std has no TLS). Reach a deployed Worker through a route on a zone that does not force HTTPS, or through a TLS-terminating proxy on the client's side.

## Host ABI

No bindings crate. The module exports `memory`, `nv_alloc(bytes)`, `nv_free(pointer, bytes)`, `nv_step(pointer, bytes)` and `nv_unavailable(pointer, bytes)`. A call is `u32 round, str method, str target, bytes body` (little-endian, strings and bytes prefixed with a u32 length); `nv_step` returns a pointer to a u32 length followed by an outcome: `0, u32 status, u32 headers, (str, str)*, bytes body` or `1, u32 count, (u32 namespace, 32-byte hash)*`, the objects it needs. The host frees it with `nv_free(pointer, 4 + length)`.

Imports, module `nv`: `object_get(namespace, key) -> i64` (length, -1 not fetched yet, -2 absent) and `object_take(out)`; `object_put(namespace, key, bytes, length) -> i32` (0, or 1 when the key holds other bytes); `object_fresh(namespace, key) -> i32` (1 when the object exists only as this context's unflushed put); `ref_get(name, length, out) -> i32` (1, 0 none, -1 no refs here); `ref_cas(name, length, expected or 0, new) -> i32`; `ref_list(prefix, length) -> i64` and `ref_take(out)`. Namespaces: 1 blob, 2 changeset, 3 tree, 256 + kind for derived.


## Auth (opt-in)

Without the `NV_AUTH_KEYS` secret the Worker answers everyone. With it (`npx wrangler secret put NV_AUTH_KEYS`, value `id:hex` entries from `nv-server keygen`, comma-separated, the first signs and all verify) every request but `/v1/health` needs a capability token from `nv-server token --scope read|land|admin --repo NAME`, checked before routing by the `nv_authorize` export: input `str keys, str repo, u64 now_s, str authorization` followed by a call, output an empty frame when allowed or an outcome with the 401/403 refusal. The body is passed only for `/v1/write`, whose ref prefix it checks.
