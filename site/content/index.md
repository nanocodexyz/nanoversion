---
title: nanoversion
eyebrow: Rust std-only · TigerStyle · Scion-class source control
lead: Version control for agent swarms. The server does every commit, rebase, merge, and land; clients fetch compressed frames by hash through identical-RPC tiers; repositories run on any object store or at the edge on Cloudflare Workers.
slug: 
layout: wide
---

<!-- raw -->
<div class="nv-metrics" role="region" aria-label="Measured highlights on commits 12e3199, f19e1c2 and a538c5a">
  <div class="nv-metric">
    <span class="nv-metric-label">Scale (durable log:)</span>
    <span class="nv-metric-value">10M files</span>
    <span class="nv-metric-note">1,002,200 changesets, 56.6M objects (60.9 GiB raw, 2.2 GiB RSS). Commit+land 2.4 ms p50; is_ancestor 12 µs.</span>
  </div>
  <div class="nv-metric">
    <span class="nv-metric-label">1,024 agents on 1 ref</span>
    <span class="nv-metric-value">1,470/s</span>
    <span class="nv-metric-note">Per-ref land combiner on durable log: store: 0 Contended, 0 CAS retries (6,635 lands/s in-process at 8 agents).</span>
  </div>
  <div class="nv-metric">
    <span class="nv-metric-label">Full checkout (frames)</span>
    <span class="nv-metric-value">59.2 MiB</span>
    <span class="nv-metric-note">LZ77 + 12-bit Huffman + trained dictionary from authoritative server vs git's 128.2 MiB pack (187.9 MiB raw).</span>
  </div>
  <div class="nv-metric">
    <span class="nv-metric-label">Tier cache hit rates</span>
    <span class="nv-metric-value">99.99%</span>
    <span class="nv-metric-note">Segment-file node daemon warm hit rate (0.18 s full checkout CPU vs git 0.62 s); regional cache 99.00% at 100 nodes.</span>
  </div>
</div>
<!-- /raw -->

## Why: agents are always online

Git was designed so every clone is a complete, offline server. When a monorepo reaches millions of files and hundreds of agents land changes concurrently, that symmetry turns into a bottleneck: clients pull gigabytes of packfiles they never read, rebase locally across stale worktrees, and retry rejected pushes in a thundering herd.

Modeled on [Anthropic's Scion](https://www.anthropic.com/engineering/redesigning-source-control) (Oct 2026) and Meta's Mononoke Bonsai data model, **nanoversion** designs for clients that are always online:

- **Per-ref land combining:** Concurrent lands resolve against the head in parallel (`Repo::land_prepare`), stack disjoint candidates in a per-ref lane (`Repo::land_round`), rewrite the root tree once, and advance the ref with a single compare-and-swap—delivering 0 `Contended` and 0 retries up to 1,024 concurrent agents.
- **Compressed frames & segment tiers:** Every object is addressed by SHA-256 of its raw bytes and stored/transmitted as a self-contained frame compressed with an in-tree LZ77 + 12-bit canonical Huffman codec, a trained 64 KiB dictionary (`Derived(200)`), and tree deltas. Per-node daemons store frames in append-only segment files (`DIR/NNNN.seg`) for single-`pread` hits.
- **Any store or Cloudflare Workers:** Host repositories on `memory`, `dir:`, durable multi-server `log:`, `shards:`, `s3://`, `postgres://`, or at the edge on [Cloudflare Workers](/workers/) (the same Rust core compiled to `wasm32`, R2 for objects, one Durable Object per repo as the land combiner, and Cloudflare's Cache API as the global CDN tier).
- **Small and verifiable:** Pure Rust `std` only with zero external runtime dependencies, verified by a deterministic fault-injecting simulator across 12 invariants and 24 planted canaries (20 core + 4 store).

## Quick taste

```cli title="Start an authoritative server on log:, clone sparsely, commit and land"
$ nv-server serve --listen 127.0.0.1:7400 --store log:/tmp/nv-repo
ok: nv-server serve listening on http://127.0.0.1:7400
$ nv clone http://127.0.0.1:7400 ./work --sparse crates/core
cloned main at 9f4c8b1e...: 18 files, fetched 21 objects (19420 bytes)
$ cd work && nv commit -m "fix(core): tighten bound check"
a31d70f2...
$ nv land
ok: landed c8b1024a... on main (rebased true, attempts 1)
working copy at c8b1024a...: 1 written, 0 removed, fetched 1 objects
```

## Measured against Scion's bar and git

Measured on commits `12e3199` (sections 1–7), `f19e1c2` (section 11), and `a538c5a` (sections 8–10 and 12) on one shared machine (4 cores of an AMD EPYC 9554, 30 GiB RAM, Linux 6.18, loopback). See [Benchmarks](/benchmarks/) for all 12 tables, the previous-wave comparison (`cfc0e67` vs now), where git still wins, and exact reproduction commands.

| Scion's bar | Scion | nanoversion (commits `12e3199` / `f19e1c2` / `a538c5a`) | git here, same workload |
| --- | --- | --- | --- |
| Changes merged per day | 30,000+ | one ref: 6,635 lands/s in-process (8 agents), 1,509/s over HTTP on durable `log:` with 128 agents and 1,470/s with 1,024, none Contended: 127 million a day | 8 agents pushing to one branch land 0.3 changes/s; 4 of 80 gave up after 30 rejected pushes |
| Developer rebase | 2.7 s | 198 µs over HTTP for a 3-file change over 10,000 upstream changes, flat from 1 to 10,000 | `git rebase` 2.5 s in a full clone; `git merge-tree` + `commit-tree` 22 ms |
| Agent source control time per change | 3.7 min, from 34 min (9.2x) | 319 ms p50 (sync, edit, commit, land through the `nv` CLI) | 3,178 ms p50, 82.9 s p99: 10x |
| CI checkout time | seconds, from minutes | CI diff via API: 7.9 ms, 6.0 KiB; sparse checkout (6,250 files): 263 ms warm; at 10M files & 1M changesets, merge base + diff 8 µs warm, 29 µs first | depth-2 partial clone + `git diff`: 1,126 ms, 2.8 MiB; partial sparse clone: 3.7 s |
| Cache hit rate per tier | over 99% | per-node daemon 99.97% after cold round (99.99% at 100 nodes); regional cache 99.00% with 100 nodes (96.9% with 32, 87.5% with 8) | no cache tier |
| Infrastructure CPU and memory | 200x less than git mirrors | agent loop: 2.4 s server CPU / 1,000 changes (150x less than git); full checkout: 3.5 s cold across 3 tiers, 0.18 s warm daemon vs git's 0.62 s | 357 s per 1,000 agent changes; 0.62 s per full clone |
| Commit cost | scales with the change | 49.9 store reads/change at 1k history (100k files), 57.1 at 100k; at 10M files: 56.7 at 1k and 63.1 at 1M, 2.4 ms p50 durable | git has no server-side commit to compare |

```diagram tier-chain
```

## Explore the documentation

<!-- raw -->
<div class="nv-cards">
  <a class="nv-card" href="/quickstart/">
    <span class="nv-card-title">02 Quickstart →</span>
    <span class="nv-card-desc">Run nv-server on log:, dir:, S3, Postgres, or memory, add cache and segment daemon tiers, and land changes.</span>
  </a>
  <a class="nv-card" href="/concepts/">
    <span class="nv-card-title">03 Concepts →</span>
    <span class="nv-card-desc">Changesets, derived data, land combining, compressed object frames, trained dictionaries, and the simulator.</span>
  </a>
  <a class="nv-card" href="/cli/">
    <span class="nv-card-title">04 CLI Reference →</span>
    <span class="nv-card-desc">Every nv, nv-server, and nanoversion-bench subcommand, flag, env var, and stats counter.</span>
  </a>
  <a class="nv-card" href="/api/">
    <span class="nv-card-title">05 HTTP API Reference →</span>
    <span class="nv-card-desc">All 23 endpoints including /v1/frames and /v1/frame, wire framing, Limits bounds, and Refusal codes.</span>
  </a>
  <a class="nv-card" href="/stores/">
    <span class="nv-card-title">06 Stores →</span>
    <span class="nv-card-desc">LogStore, ShardedStore, FramedStore compression wrapper, DirStore, S3, Postgres, and R2 + DO.</span>
  </a>
  <a class="nv-card" href="/workers/">
    <span class="nv-card-title">07 Cloudflare Workers →</span>
    <span class="nv-card-desc">Deploy nanoversion at the edge: wasm32 step machine, R2 objects, Durable Object combiner, and CDN Cache API.</span>
  </a>
  <a class="nv-card" href="/architecture/">
    <span class="nv-card-title">08 Architecture →</span>
    <span class="nv-card-desc">Inline SVG diagrams of the tier chain, land combining, Cloudflare Workers edge, and data model.</span>
  </a>
  <a class="nv-card" href="/benchmarks/">
    <span class="nv-card-title">09 Benchmarks →</span>
    <span class="nv-card-desc">All 12 benchmark tables (up to 10M files, 1M changesets, 1,024 agents, 100 nodes) plus Workers DO numbers.</span>
  </a>
  <a class="nv-card" href="/contributing/">
    <span class="nv-card-title">10 Contributing →</span>
    <span class="nv-card-desc">TigerStyle rules, scripts/check (native + wasm32), 12 simulator invariants, and all 24 planted canaries.</span>
  </a>
  <a class="nv-card" href="/ds/">
    <span class="nv-card-title">11 Design System →</span>
    <span class="nv-card-desc">Tokens, Commit Mono scale, light/dark palette, VCS visual glyphs, and every plain HTML/CSS component.</span>
  </a>
</div>
<!-- /raw -->
