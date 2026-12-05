---
title: nanoversion
eyebrow: Rust std-only · TigerStyle · Scion-class source control
lead: Version control for agent swarms. The server does every commit, rebase, merge, and land; clients fetch only the trees and blobs they ask for through identical-RPC tiers; the repository lives in any object store.
slug: 
layout: wide
---

<!-- raw -->
<div class="nv-metrics" role="region" aria-label="Measured highlights on commit cfc0e67">
  <div class="nv-metric">
    <span class="nv-metric-label">Land throughput (HTTP)</span>
    <span class="nv-metric-value">3,400/s</span>
    <span class="nv-metric-note">8 agents on one ref (4,193/s in-process). 294M lands/day extrapolated vs Scion's 30,000+/day.</span>
  </div>
  <div class="nv-metric">
    <span class="nv-metric-label">Server-side rebase</span>
    <span class="nv-metric-value">137 µs</span>
    <span class="nv-metric-note">3-file change over 10,000 upstream changes over HTTP. Flat from 1 to 10,000 vs git rebase 2.1 s and Scion 2.7 s.</span>
  </div>
  <div class="nv-metric">
    <span class="nv-metric-label">Agent loop (p50)</span>
    <span class="nv-metric-value">193 ms</span>
    <span class="nv-metric-note">sync, edit, commit, land via nv CLI. 12x faster than git (2,394 ms p50, 97.5 s p99, 209 retries).</span>
  </div>
  <div class="nv-metric">
    <span class="nv-metric-label">Server CPU (agent loop)</span>
    <span class="nv-metric-value">145x less</span>
    <span class="nv-metric-note">1.75 s server CPU per 1,000 agent changes vs git's 253 s. Per-node daemon warm hit rate: 99.97%.</span>
  </div>
</div>
<!-- /raw -->

## Why: agents are always online

Git was designed so every clone is a complete, offline server. When a monorepo reaches hundreds of thousands of files and swarms of coding agents and CI jobs check out and land changes all day, that symmetry turns into a bottleneck: clients pull gigabytes of packfiles they never read, rebase locally across stale worktrees, and retry rejected pushes in a thundering herd.

Modeled on [Anthropic's Scion](https://www.anthropic.com/engineering/redesigning-source-control) (Oct 2026) and Meta's Mononoke Bonsai data model, **nanoversion** designs for clients that are always online:

- **Server-side writes:** Every commit, rebase, merge, diff, history, and blame call runs on stateless `nv-server` instances. Cost scales with the size of the change, never the repository or its history.
- **Want-only tiered fetch:** Clients never tell the server what they have. They ask for immutable objects by SHA-256 hash through identical-RPC tiers (`daemon` -> `cache` -> `serve`). Sparse and checkout-free workflows fall out naturally.
- **Immutable store + CAS refs:** Blobs, changesets, trees, and derived indices live in any object store (`memory`, `dir:`, `log:`, `shards:`, `s3://`, `postgres://`, and Cloudflare R2 + Durable Objects on Workers). Refs are the only mutable state, updated via a single compare-and-swap.
- **Small and verifiable:** Pure Rust standard library with zero external runtime dependencies: custom SHA-256 (with x86 SHA extensions), HTTP/1.1, S3 SigV4, and Postgres wire protocol v3, tested by a deterministic fault-injecting simulator and 15 planted canaries.

## Quick taste

```cli title="Start an authoritative server, clone sparsely, commit and land"
$ nv-server serve --listen 127.0.0.1:7400 --store dir:/tmp/nv-repo
ok: nv-server serve listening on http://127.0.0.1:7400
$ nv clone http://127.0.0.1:7400 ./work --sparse crates/core
cloned main at 9f4c8b1e...: 18 files, fetched 21 objects (48120 bytes)
$ cd work && nv commit -m "fix(core): tighten bound check"
a31d70f2...
$ nv land
ok: landed c8b1024a... on main (rebased true, attempts 1)
working copy at c8b1024a...: 1 written, 0 removed, fetched 1 objects
```

## Measured against Scion's bar and git

Measured on commit `cfc0e67` on one machine (4 cores of an AMD EPYC 9554, 14 GiB RAM, Linux 6.18, loopback) using `bin/nanoversion-bench` on a synthetic 100,000-file (~2 KB each) repository with 10,000 changesets on `main`. Full tables, reproduction flags, and where git still wins live on [Benchmarks](/benchmarks/).

| Scion's bar | Scion | nanoversion (commit `cfc0e67`) | git, same workload |
| --- | --- | --- | --- |
| Changes merged per day | 30,000+ | 4,193 lands/s on one ref in-process (8 agents), 3,400/s over HTTP: 294 million a day extrapolated | 8 agents pushing to one branch land 0.5 changes/s; 3 of 80 changes gave up after 30 rejected pushes |
| Developer rebase | 2.7 s | 137 µs over HTTP for a 3-file change over 10,000 upstream changes, flat from 1 to 10,000 | `git rebase` 2.1 s in a full clone; `git merge-tree` + `commit-tree` 27.5 ms |
| Agent source control time per change | 3.7 min, from 34 min (9.2x) | 193 ms p50 (sync, edit, commit, land through the `nv` CLI) | 2,394 ms p50, 97.5 s p99 (pull --rebase, edit, commit, push with retries): 12x |
| CI checkout time | seconds, from minutes | CI diff of head against its merge base via API: 0.6 ms, 3.8 KiB; sparse checkout of 6,250 files: 197 ms warm | depth-2 partial clone + `git diff`: 647 ms, 2.8 MiB; partial sparse clone: 2.0 s |
| Cache hit rate per tier | over 99% | per-node daemon 99.97% after its cold round; regional cache 87.5% with 8 nodes behind it | no cache tier |
| Infrastructure CPU and memory | 200x less than git mirrors | agent loop: 1.75 s of server CPU per 1,000 changes, 145x less than git; full checkout: 4.9 s cold, 6x git's 0.8 s | 253 s per 1,000 agent changes; 0.8 s per full clone |
| Commit cost | scales with the change | 49.9 object reads from the store per change with 1,000 changesets of history, 57.1 with 100,000; 49.9 at 10,000 and at 1,000,000 files | git has no server-side commit to compare |

```diagram tier-chain
```

## Explore the documentation

<!-- raw -->
<div class="nv-cards">
  <a class="nv-card" href="/quickstart/">
    <span class="nv-card-title">02 Quickstart →</span>
    <span class="nv-card-desc">Run nv-server on memory, directory, S3, or Postgres, add cache and daemon tiers, and land your first change.</span>
  </a>
  <a class="nv-card" href="/concepts/">
    <span class="nv-card-title">03 Concepts →</span>
    <span class="nv-card-desc">Changesets, recursive derived data, server-side rebase and CAS land, want-only fetch, and the simulator.</span>
  </a>
  <a class="nv-card" href="/cli/">
    <span class="nv-card-title">04 CLI Reference →</span>
    <span class="nv-card-desc">Every nv and nv-server subcommand, flag, environment variable, exit code, and stdin edit format.</span>
  </a>
  <a class="nv-card" href="/api/">
    <span class="nv-card-title">05 HTTP API Reference →</span>
    <span class="nv-card-desc">All 21 endpoints in crates/protocol and nv-server, binary wire encodings, Limits bounds, and refusal mapping.</span>
  </a>
  <a class="nv-card" href="/stores/">
    <span class="nv-card-title">06 Stores →</span>
    <span class="nv-card-desc">URL schemes, atomic puts, and CAS mechanics across memory, dir:, S3, Postgres, and Cloudflare.</span>
  </a>
  <a class="nv-card" href="/architecture/">
    <span class="nv-card-title">07 Architecture →</span>
    <span class="nv-card-desc">Inline SVG diagrams of the tier chain, lock-free land loop, and immutable + derived data model.</span>
  </a>
  <a class="nv-card" href="/benchmarks/">
    <span class="nv-card-title">08 Benchmarks →</span>
    <span class="nv-card-desc">All 7 benchmark tables from commit cfc0e67, bottlenecks seen, where git wins, and repro commands.</span>
  </a>
  <a class="nv-card" href="/contributing/">
    <span class="nv-card-title">09 Contributing →</span>
    <span class="nv-card-desc">TigerStyle rules, scripts/check gate, deterministic simulator invariants, and the 11 planted canaries.</span>
  </a>
  <a class="nv-card" href="/ds/">
    <span class="nv-card-title">10 Design System →</span>
    <span class="nv-card-desc">Tokens, Commit Mono type scale, light/dark palette, VCS visual glyphs, and every plain HTML/CSS component.</span>
  </a>
</div>
<!-- /raw -->
