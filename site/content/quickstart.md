---
title: Quickstart
eyebrow: 02 · Guide
lead: Build the workspace, start an authoritative server on any object store, wire up optional cache tiers, and run a full or checkout-free agent workflow in minutes.
slug: quickstart
---

## Build from source

nanoversion has zero external Rust dependencies. Building the entire workspace requires only a standard Rust toolchain.

```cli title="Clone, build release binaries, and run the full check gate"
$ git clone https://github.com/nanocodexyz/nanoversion.git
$ cd nanoversion
$ cargo build --release --workspace
$ ./scripts/check
ok: seeds 0..200 steps 400: ok ...
ok: canaries: 15 caught, 0 survived
```

The release binaries live in `target/release/`:

- `nv-server` — authoritative server (`serve`), regional in-memory LRU (`cache`), and per-node disk LRU (`daemon`).
- `nv` — client CLI for sparse/full clones, commits, server-side lands, syncs, history, blame, and checkout-free writes.
- `nanoversion-sim` — deterministic swarm simulator with fault injection and canaries.
- `nanoversion-bench` — head-to-head benchmark harness against Scion's bar and git.

## Start the authoritative server

Pick any store backend with `--store`. All native backends share the exact same HTTP API and CAS semantics.

````tabs
=== Log (multi-server)
```cli title="Append-only segment log store (log:/path or shards:URL|URL)"
$ nv-server serve --listen 127.0.0.1:7400 --store log:/tmp/nv-log
ok: nv-server serve listening on http://127.0.0.1:7400
```
=== Directory
```cli title="Local directory store (atomic temp + fsync + hardlink)"
$ nv-server serve --listen 127.0.0.1:7400 --store dir:/tmp/nv-store
ok: nv-server serve listening on http://127.0.0.1:7400
```
=== Memory
```cli title="In-memory store (64-shard RwLock, ephemeral)"
$ nv-server serve --listen 127.0.0.1:7400 --store memory --workers 64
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
````

```callout note
For S3 and Postgres, credentials passed via `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `PGUSER`, and `PGPASSWORD` override credentials in the URL. Neither store speaks TLS directly (std only); terminate TLS in a sidecar or run on a private network.
```

## Optional: add cache and daemon tiers

To mirror production checkout architecture locally, chain a regional in-memory cache and a per-node on-disk daemon in front of `serve`. Every tier answers the identical object RPCs (`GET /v1/object/...`, `POST /v1/objects`) and reports counters at `GET /v1/stats`.

```cli title="Three-tier chain on loopback"
$ nv-server cache --listen 127.0.0.1:7401 --upstream http://127.0.0.1:7400 --bytes-max 268435456 &
$ nv-server daemon --listen 127.0.0.1:7402 --upstream http://127.0.0.1:7401 --dir /tmp/nv-daemon --bytes-max 268435456 &
$ curl -fs http://127.0.0.1:7402/v1/health
ok
```

Pass `--objects http://127.0.0.1:7402` to `nv clone` so object reads go through the daemon while mutations go directly to the authoritative server.

## Seed a repo without a checkout (`nv write`)

Cloud agents and CI jobs can commit and land files straight over HTTP with `nv write`, streaming edits on stdin with no local working copy.

```cli title="Create an initial commit and land it on main"
$ printf 'put README.md 14\n# hello world\n\nput src/app.rs 26\nfn main() { println!(); }\n\n' | nv write --server http://127.0.0.1:7400 --ref main -m "init: seed repo"
committed 5a91d2b4e7...
ok: landed 5a91d2b4e7... (rebased false, attempts 1)
```

Each edit record on stdin is either `put PATH LENGTH [file|exec|link]` followed by a newline, `LENGTH` exact bytes, and an optional newline, or `delete PATH`. Pass `--no-land` to create a changeset without moving the ref.

## Clone, sparse clone, commit, land and sync

```cli title="Full clone, edit, commit, and server-side land"
$ nv clone http://127.0.0.1:7400 ./work-a --objects http://127.0.0.1:7402
cloned main at 5a91d2b4e7...: 2 files, fetched 4 objects (312 bytes)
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

For large monorepos, pass `--sparse dir1,dir2` so `nv` walks only the trees leading to those prefixes and fetches only their blobs:

```cli title="Sparse clone and sync"
$ nv clone http://127.0.0.1:7400 ./work-sparse --objects http://127.0.0.1:7402 --sparse src
cloned main at 8c01f93a...: 2 files, fetched 4 objects (341 bytes)
$ cd work-sparse && nv sync
up to date at 8c01f93a...
```

## Concurrent lands from two agents

When two agents clone at the same base, edit different files (or different lines of the same file), and run `nv land` concurrently, the server rebases the second changeset onto the first automatically and advances `main` via compare-and-swap. If both edit the same line, the server refuses with HTTP `409 Conflict` naming the exact conflicting path(s):

```cli title="Same-line conflict refusal"
$ nv land
err: nv: conflict in 1 paths:
err:   shared.txt
```

Run `scripts/e2e.sh` to execute a complete local integration test of all three tiers, concurrent lands, conflict detection, sparse clones, history, blame, and `/v1/stats`.
