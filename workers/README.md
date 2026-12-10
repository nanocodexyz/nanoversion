# nanoversion on Cloudflare Workers

The nanoversion server at the edge: the same Rust core compiled to wasm32, objects in R2, refs in one Durable Object per repository that also combines lands. It speaks the HTTP protocol of crates/protocol, so `nv` clones, commits and lands against a Worker URL unchanged.

## Layout

- `src/index.ts`: the Worker. Routes `/v1/...` (repository `default`) and `/{repo}/v1/...`. Writes commit in the isolate and land through the repository's Durable Object over RPC; ref reads and ref mutations go to the object; frames come from the Cache API, the isolate, the object's pack index or R2; everything else runs in the isolate.
- `src/repo.ts`: `RepoObject`, the Durable Object: SQLite tables `log` (the ring of unflushed batches with the refs they move), `refs`, `packindex` (one row per flushed pack), `warm` and `meta`, and the RPC methods `land`, `call`, `objects`, `dictionary` and `stats`.
- `src/packindex.ts`: pack index rows and the in-memory fingerprint index over them.
- `src/lanes.ts`: which lane (Durable Object) holds a ref, and merging ref lists and stats across lanes.
- `src/combiner.ts`: batches calls into one round step, pipelines batches, writes each batch as one pack, publishes refs in order and asks for a dictionary once it has samples.
- `src/pack.ts`: packs in the native segment record format.
- `src/steps.ts`: the step loop (call, fetch what it needs, call again).
- `src/engine.ts`: the wasm instance and the host functions it imports.
- `src/git.ts`: read-only Git Smart-HTTP (`/{repo}.git`) supporting full clones, shallow `--depth` clones, and incremental `git fetch`.
- `build.sh`: builds `crates/wasm` for wasm32-unknown-unknown into `build/nanoversion.wasm`; wrangler runs it before dev and deploy.

## Bindings (wrangler.toml)

| binding | kind | holds |
| --- | --- | --- |
| `OBJECTS` | R2 bucket `nanoversion-edge-objects` | packs at `{repo}/packs/{uuid}`, objects written outside packs at `{repo}/{namespace}/{hex}`, a mirror of refs at `{repo}/refs/{name}`; every object is a native frame |
| `REPOS` | Durable Object class `RepoObject` (SQLite-backed, migration `v1`) | refs, the pack index and the warm set, one object per repository |
| `CACHE_BYTES_MAX` | var | frame cache bound per Worker isolate (32 MiB) |
| `REPO_CACHE_BYTES_MAX` | var | frame cache bound per Durable Object (64 MiB) |
| `LANES` | var | Durable Objects per new repository, refs spread over them by name (default `128`, `LANES_MAX = 1024`) |
| `MIRROR_REFS` | var, optional | `0` stops mirroring refs into R2 |
| `NV_AUTH_KEYS` | secret, optional | turns on capability tokens (repositories are public by default when unset) |

## Run locally

```
cd workers
bun install
bunx wrangler dev --port 8787
nv write --server http://127.0.0.1:8787 --ref main -m seed < edits
nv clone http://127.0.0.1:8787 copy
```

`bun run bench -- 128 160` drives the isolate's commit step and the Durable Object's `Combiner` under Bun with an in-memory bucket and prints lands/s, Durable Object and isolate time per land, batch sizes, R2 writes and bytes per land. `LATENCY_MS=30` delays every bucket call.

`bun run load -- --url http://127.0.0.1:8787 --agents 64 --lands 20` drives a running Worker (wrangler dev or deployed, HTTP or HTTPS): agents write and land 2-file changes on a fresh ref (`bench/...`), then `--checkouts N` full checkouts walk the head's trees (`/v1/objects`) and fetch every blob (`--checkout-mode frames` batches `/v1/frames`, `get` fetches each `/v1/frame` to measure the Cache API, `pack` fetches `/v1/pack/changeset/{head}` and any subdirectory pack it leaves out). WebSocket transport (`--transport ws`) coalesces multiple writes per frame by default; pass `--no-ws-coalesce` to send one write per frame (`--ws-coalesce` is accepted as a compatibility flag). It prints JSON: lands/s, write latency p50/p90/p99, batches and packs, checkout throughput and cache tiers, cost counts per land (Durable Object requests, R2 class A/B, SQLite rows) and list-price dollars per million lands. `NV_TOKEN` sends a capability token, `CF_ACCESS_CLIENT_ID`/`CF_ACCESS_CLIENT_SECRET` a Cloudflare Access service token, `--header 'name: value'` anything else; `CF_API_TOKEN` and `CF_ACCOUNT_ID` add Worker and Durable Object CPU time and R2 operations from the GraphQL analytics API.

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

## Git Smart-HTTP

Every repository is exposed as a read-only Git Smart-HTTP mirror at `/{repo}.git` (up to `4096` commits per graph):

- `git clone <url>/{repo}.git`: full clone of all refs and reachable objects.
- `git clone --depth N <url>/{repo}.git`: shallow clones via the `shallow` capability and `deepen` negotiation, emitting `shallow` / `unshallow` boundary lines so `git fsck --full` succeeds.
- `git fetch`: incremental fetch honoring client `have` commits and emitting `ACK <sha>`, excluding ancestor commits, trees, and blobs the client already holds.
- `git-receive-pack` returns `403` directing writes to `nv` or the GitHub Bridge SDK (`sdk/bridge`).

## Deploy

```
cd workers
bun install
bunx wrangler login
bunx wrangler r2 bucket create nanoversion-edge-objects
bunx wrangler deploy
```

`nv` speaks HTTPS, so it clones and lands against the deployed `https://` URL. Objects are addressed by BLAKE3 and stored as frames in packs, so a bucket written by an older deployment (raw SHA-256 objects) is not readable: use a new repository path or a new bucket.

Measure it:

```
bun run load -- --url https://WORKER_HOST/load1 --agents 128 --lands 20 --seed-files 1000 --checkouts 100 --checkout-parallel 16
bun run load -- --url https://WORKER_HOST/load2 --agents 16 --lands 10 --checkouts 50 --checkout-mode get
bun run load -- --url https://WORKER_HOST/load3 --agents 16 --lands 10 --checkouts 2000 --checkout-parallel 64 --checkout-mode pack
bun run load -- --url https://WORKER_HOST/load4 --agents 512 --refs 64 --lands 20
```

## Host ABI

No bindings crate. The module exports `memory`, `nv_alloc(bytes)`, `nv_free(pointer, bytes)`, `nv_step(pointer, bytes)`, `nv_unavailable(pointer, bytes)`, `nv_reset()` (drops the instance's framed store and its decoded cache) and `nv_authorize`. Objects crossing the ABI are frames. A call is `u32 round, str method, str target, bytes body` (little-endian, strings and bytes prefixed with a u32 length); `nv_step` returns a pointer to a u32 length followed by an outcome: `0, u32 status, u32 headers, (str, str)*, bytes body` or `1, u32 count, (u32 namespace, 32-byte hash)*`, the objects it needs. The host frees it with `nv_free(pointer, 4 + length)`.

Imports, module `nv`: `object_get(namespace, key) -> i64` (length, -1 not fetched yet, -2 absent) and `object_take(out)`; `object_put(namespace, key, bytes, length) -> i32` (0, or 1 when the key holds other bytes); `object_fresh(namespace, key) -> i32` (1 when the object exists only as this context's unflushed put); `ref_get(name, length, out) -> i32` (1, 0 none, -1 no refs here); `ref_cas(name, length, expected or 0, new) -> i32`; `ref_list(prefix, length) -> i64` and `ref_take(out)`. Namespaces: 1 blob, 2 changeset, 3 tree, 256 + kind for derived.

## Access & Auth (opt-in)

Repositories are public by default: without the `NV_AUTH_KEYS` secret the Worker serves all reads and writes without authentication. With it (`bunx wrangler secret put NV_AUTH_KEYS`, value `id:hex` entries from `nv-server keygen`, comma-separated, the first signs and all verify) every request but `/v1/health` needs a capability token from `nv-server token --scope read|land|admin --repo NAME`, checked before routing by the `nv_authorize` export: input `str keys, str repo, u64 now_s, str authorization` followed by a call, output an empty frame when allowed or an outcome with the 401/403 refusal. The body is passed only for `/v1/write`, whose ref prefix it checks.
