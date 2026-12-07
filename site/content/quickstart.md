---
title: Quickstart
eyebrow: 02 · Guide
lead: Build the workspace, start an authoritative server on any object store (with land combining and frame compression on by default), chain cache and segment daemon tiers, and land your first change.
slug: quickstart
---

## Install

Install prebuilt `nv` and `nv-server` release binaries for macOS (Apple Silicon / Intel) and Linux:

```bash title="Install nv and nv-server to ~/.local/bin"
curl -fsSL https://nanoversion.nanocode.xyz/install.sh | sh
```

Set `NV_INSTALL_DIR` to customize the destination directory or `NV_VERSION=v0.1.0` to pin a release. You can also clone any hosted repository read-only with standard Git:

```bash title="Read-only Git Smart-HTTP clone"
git clone https://nanoversion.nanocode.xyz/<repo>.git
```

## Build from source

nanoversion has zero external Rust dependencies. `scripts/check` formats, lints, builds both native and `wasm32-unknown-unknown` targets, and runs the simulator sweep plus all 24 canaries.

```cli title="Clone, build release binaries, and run the full check gate"
$ git clone https://github.com/nanocodexyz/nanoversion.git
$ cd nanoversion
$ cargo build --release --workspace
$ ./scripts/check
ok: seeds 0..200 steps 400: ok ...
ok: canaries: 24 caught, 0 survived
```

The release binaries live in `target/release/`:

- `nv-server` — authoritative server (`serve`), regional in-memory LRU (`cache`), and per-node segment-file LRU (`daemon`).
- `nv` — client CLI for sparse/full clones, commits, server-side lands, syncs, history, blame, and checkout-free writes.
- `nanoversion-sim` — deterministic swarm simulator with fault injection, 12 invariants, and 24 canaries.
- `nanoversion-bench` — benchmark harness covering Scion's bar, git comparison, 10M-file `scale`, multi-server `fleet`, and 100-node `fanout`.

## Start the authoritative server

Pick any store backend with `--store`. By default, `nv-server serve` enables frame compression (`--compress on`), per-ref land combining (`--land-combiner on`), and durable log writes (`--sync-writes 1`).

````tabs
=== Log (recommended)
```cli title="Append-only segment log store (supports N servers sharing one store)"
$ nv-server serve --listen 127.0.0.1:7400 --store log:/tmp/nv-log
ok: nv-server serve listening on http://127.0.0.1:7400
```
=== Sharded
```cli title="Sharded store across multiple backends separated by |"
$ nv-server serve --listen 127.0.0.1:7400 --store "shards:log:/tmp/nv-s0|log:/tmp/nv-s1"
ok: nv-server serve listening on http://127.0.0.1:7400
```
=== Directory
```cli title="One-file-per-object directory store (atomic temp + fsync + hardlink)"
$ nv-server serve --listen 127.0.0.1:7400 --store dir:/tmp/nv-store
ok: nv-server serve listening on http://127.0.0.1:7400
```
=== S3 / MinIO
```cli title="S3-compatible store (SigV4 path-style, plain HTTP)"
$ export AWS_ACCESS_KEY_ID="minioadmin"
$ export AWS_SECRET_ACCESS_KEY="minioadmin"
$ nv-server serve --listen 127.0.0.1:7400 --store "s3://127.0.0.1:9000/nanoversion?region=us-east-1&prefix=prod"
ok: nv-server serve listening on http://127.0.0.1:7400
```
=== Postgres
```cli title="Postgres wire protocol v3 (TCP SCRAM-SHA-256 or Unix socket)"
$ export PGUSER="nanoversion"
$ export PGPASSWORD="secret"
$ nv-server serve --listen 127.0.0.1:7400 --store "postgres://127.0.0.1:5432/nanoversion"
ok: nv-server serve listening on http://127.0.0.1:7400
```
=== Memory
```cli title="In-memory store (64-shard RwLock, ephemeral)"
$ nv-server serve --listen 127.0.0.1:7400 --store memory --workers 64
ok: nv-server serve listening on http://127.0.0.1:7400
```
````

```callout note
Want serverless edge hosting with zero servers to manage? See [Cloudflare Workers](/workers/) to run the exact same Rust core as `wasm32` over R2 and a Durable Object land combiner with `npx wrangler dev` / `npx wrangler deploy`.
```

## Optional: add cache and segment daemon tiers

Chain a regional in-memory cache and a per-node segment-file daemon in front of `serve`. Both tiers serve identical frame/object endpoints (`POST /v1/frames`, `GET /v1/frame/...`, `POST /v1/objects`, `GET /v1/object/...`), coalesce concurrent misses, and report counters at `GET /v1/stats`.

```cli title="Three-tier chain on loopback"
$ nv-server cache --listen 127.0.0.1:7401 --upstream http://127.0.0.1:7400 --bytes-max 268435456 &
$ nv-server daemon --listen 127.0.0.1:7402 --upstream http://127.0.0.1:7401 --dir /tmp/nv-daemon --bytes-max 268435456 --segment-bytes-max 67108864 &
$ curl -fs http://127.0.0.1:7402/v1/health
ok
```

Pass `--objects http://127.0.0.1:7402` to `nv clone` so frame fetches flow through the daemon while mutations go directly to the authoritative server.

## Seed a repo without a checkout (`nv write`)

Cloud agents and CI jobs commit and land files straight over HTTP with `nv write`, streaming edits on stdin with no local working copy. With the land combiner enabled, `POST /v1/write` uses `commit_for_land` to skip building candidate trees that rebase would immediately discard.

```cli title="Create an initial commit and land it on main"
$ printf 'put README.md 14\n# hello world\n\nput src/app.rs 26\nfn main() { println!(); }\n\n' | nv write --server http://127.0.0.1:7400 --ref main -m "init: seed repo"
committed 5a91d2b4e7...
ok: landed 5a91d2b4e7... (rebased false, attempts 1)
```

## Clone, sparse clone, commit, land and sync

```cli title="Full clone, edit, commit, and server-side land"
$ nv clone http://127.0.0.1:7400 ./work-a --objects http://127.0.0.1:7402
cloned main at 5a91d2b4e7...: 2 files, fetched 4 objects (198 bytes)
$ cd work-a
$ echo 'pub fn version() -> u32 { 1 }' > src/lib.rs
$ nv status
A src/lib.rs
$ nv diff
--- a/src/lib.rs
+++ b/src/lib.rs
` -1,0 +1,1 `
+pub fn version() -> u32 { 1 }
$ nv commit -m "feat: add version helper"
8c01f93a...
$ nv land
ok: landed 8c01f93a... on main (rebased false, attempts 1)
working copy at 8c01f93a...: 0 written, 0 removed, fetched 0 objects
```

For large monorepos, pass `--sparse dir1,dir2` so `nv` walks only the trees leading to those prefixes and fetches only their compressed frames:

```cli title="Sparse clone and sync"
$ nv clone http://127.0.0.1:7400 ./work-sparse --objects http://127.0.0.1:7402 --sparse src
cloned main at 8c01f93a...: 2 files, fetched 4 objects (214 bytes)
$ cd work-sparse && nv sync
up to date at 8c01f93a...
```

## End-to-end verification scripts

- `scripts/e2e.sh` — runs `nv-server serve`, `cache`, and `daemon` locally with concurrent lands, rebase, same-line conflict refusal, sparse clone, history, blame, and `/v1/stats`.
- `scripts/e2e-workers.sh` — builds `crates/wasm` for `wasm32-unknown-unknown`, starts `wrangler dev` with local R2 and Durable Object emulation, and verifies the full `nv` workflow against the edge Worker.
