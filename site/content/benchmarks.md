---
title: Benchmarks
eyebrow: 09 · Internals
lead: Complete measurements from README.md ("## Measured", master c877d97) across commits 12e3199, f19e1c2, and a538c5a: up to 10,000,000 files, 1,002,200 changesets, 1,024 agents on one ref, and 100 node daemons behind one cache.
slug: benchmarks
---

## Measurement environment & reproduction

Measured on commits **`12e3199`** (sections 1–7), **`f19e1c2`** (section 11), and **`a538c5a`** (sections 8–10 and 12) on one machine: **4 cores of an AMD EPYC 9554, 30 GiB RAM, Linux 6.18.56**, everything over loopback. The machine was shared with four other agents building and benchmarking concurrently (and restarted six times under that load), so wall-clock rates are noisier and lower than on an idle host. Large stores live on local ext4 disk (virtiofs root costs 1.6 ms per created+fsynced file).

```cli title="Reproduce all 12 benchmark sections"
$ cargo build --release --workspace
$ sudo sysctl -w net.netfilter.nf_conntrack_max=262144 net.core.somaxconn=8192 net.ipv4.tcp_max_syn_backlog=16384
$ sudo prlimit --pid $$ --nproc=200000:200000
$ nice -n 19 target/release/nanoversion-bench --markdown --sizes 10000,100000,1000000
$ nice -n 19 target/release/nanoversion-bench --markdown --sections fleet --fleet-servers 1,2,4 --fleet-agents 128,1024
$ nice -n 19 target/release/nanoversion-bench --markdown --sections fanout --fanout-daemons 32,100
$ nice -n 19 target/release/nanoversion-bench --markdown --sections scale --scale-files 10000000 --scale-history 1000000 --scale-checkpoints 1000,10000,100000,300000,600000,1000000 --scale-store log:/tmp/scale/big
```

Default sections take ~11 minutes, `fleet` 2 min, `fanout` 2.5 min, and `scale` 3 min to import 10M files plus 32 min to reach 1,000,000 changesets (`--framed` stores a third of the bytes and builds ~2.5x slower).

## This wave vs previous measurement (`cfc0e67`)

| Metric | Previous (`cfc0e67`) | Now (`12e3199` / `f19e1c2` / `a538c5a`) |
| --- | --- | --- |
| Largest repository built and queried | 100,000 files with 100,000 changesets; 1,000,000 files with 1,000 | 10,000,000 files with 1,002,200 changesets on durable `log:` (60.9 GiB raw, 56.6M objects, 2.0 GiB index, 2.2 GiB RSS) |
| Commit+land cost at deepest point | 210 µs p50, 57.1 store reads/change at 100k changesets (memory) | 2.4 ms p50 with two fsyncs per land, 63.1 store reads/change at 1,000,000 changesets on 10,000,000 files |
| `is_ancestor` & `merge_base` over whole history | not measured | `is_ancestor` 12 µs (1.6 ms from disk), `merge_base` 13 µs, CI diff 8 µs over 1,000,000 changesets |
| One hot ref, 128 agents over HTTP | 2,253 lands/s, 681 Contended, 33,452 CAS retries (memory) | 1,509 lands/s on durable `log:`, 0 Contended, 0 retries (land combiner; shared machine) |
| Agents on one ref | up to 128 | 1,024: 1,470 lands/s, 0 Contended |
| Authoritative servers over one store | 1 | 1, 2 and 4 `nv-server` processes over one `log:` store (4 shared cores) |
| `nv-server serve` RSS | 3.9 GiB (memory store held whole repo) | 208 to 629 MiB over `log:` with 128 to 1,024 agents |
| Full checkout bytes from authoritative server | 187.9 MiB raw objects | 59.2 MiB of frames (git's pack is 128.2 MiB) |
| Node daemon CPU, cold full checkout | 3.5 s (one file per object) | 1.6 s (segment files); 0.18 s warm (vs git 0.62 s) |
| Regional cache hit rate | 87.5% with 8 nodes | 99.00% with 100 nodes, 96.88% with 32; node daemons 99.99% |

## Against Scion's bar

| Scion's bar | Scion | nanoversion here | git here, same workload |
| --- | --- | --- | --- |
| Changes merged per day | 30,000+ | one ref: 6,635 lands/s in-process (8 agents), 1,509/s over HTTP on durable `log:` with 128 agents and 1,470/s with 1,024, none Contended: 127 million a day | 8 agents pushing to one branch land 0.3 changes/s; 4 of 80 gave up after 30 rejected pushes |
| Developer rebase | 2.7 s | 198 µs over HTTP for a 3-file change over 10,000 upstream changes, flat from 1 to 10,000 | `git rebase` 2.5 s in a full clone; `git merge-tree` + `commit-tree` 22 ms |
| Agent source control time per change | 3.7 min, from 34 min (9.2x) | 319 ms p50 (sync, edit, commit, land through `nv` CLI) | 3,178 ms p50, 82.9 s p99: 10x |
| CI checkout time | seconds, from minutes | CI diff vs merge base via API: 7.9 ms, 6.0 KiB; sparse checkout (6,250 files): 263 ms warm; at 10M files & 1M changesets, merge base + diff 8 µs warm, 29 µs first | depth-2 partial clone + `git diff`: 1,126 ms, 2.8 MiB; partial sparse clone: 3.7 s |
| Cache hit rate per tier | over 99% | per-node daemon 99.97% after cold round (99.99% @ 100 nodes); regional cache 99.00% with 100 nodes (96.9% with 32, 87.5% with 8) | no cache tier |
| Infrastructure CPU and memory | 200x less than git mirrors | agent loop: 2.4 s server CPU / 1,000 changes (150x less than git); full checkout: 3.5 s cold across three tiers, 0.18 s warm daemon vs git's 0.62 s | 357 s per 1,000 agent changes; 0.62 s per full clone |
| Commit cost | scales with the change | 49.9 store reads/change at 1k history (100k files), 57.1 at 100k; at 10M files: 56.7 at 1k and 63.1 at 1M, commit+land 2.4 ms p50 durable | git has no server-side commit |

## Where git wins & bottlenecks seen

### Where git wins

- **Full checkout, cold server CPU:** `git upload-pack` with a bitmap spends 0.62 s vs 3.5 s cold across the three tiers (serve 0.35 s, cache 1.5 s, daemon 1.6 s) framing, verifying, and storing 109,119 objects. With a warm daemon, nanoversion drops to 0.18 s—3.4x below git.
- **Cold full checkout, wall time:** 8.7 s for git vs 9.1 s for nanoversion (4.7 s once the daemon is warm).
- **Storage:** 128.2 MiB git pack (100k files, 20,010 changesets) vs 628 MiB raw or 214 MiB through `FramedStore` (1.7x git's pack, including derived content trees, history trees, and ancestry). At 10M files and 1M changesets, the raw `log:` store holds 60.9 GiB.
- **Write path CPU:** Framing every object with the trained dictionary increased 100k-file HTTP import from 6.4 s raw to 26.4 s.

### Bottlenecks seen

1. **More servers do not add throughput on 4 shared cores:** In table 11, 1 server hits 1,509 lands/s and 60,506 reads/s; 2 and 4 servers share the same 4 cores and pay peer-tail refresh overhead on misses (`N - 1` unsealed tails). Showing linear scaling needs separate server machines and a cheaper refresh.
2. **One ref is one lane:** Combining eliminates `Contended` and CAS retries, but one ref flows through one lane thread (~1,500 lands/s here, p50 growing with queue depth from 79 ms at 128 agents to 629 ms at 1,024).
3. **Thread per connection:** Each HTTP connection occupies one worker thread, so 1,024 agents with 2 connections each require 2,112 workers per server.
4. **History of a very hot file is linear in its touches:** At 1M changesets, a file modified >10,000 times hits `history_entries_max` (10,000) in 5.5 s from disk (294 ms warm, 8 store reads/entry). Blame is stored once per touch: 4.4 s first time, 15 µs warm.
5. **Commit cost is flat, not constant:** Store reads rise modestly from 56.7 at 1k changesets to 62–65 between 100k and 1M (skip-list ancestry, deeper history trees); puts stay 41–44 and commit+land 1.9–3.1 ms p50 with two fsyncs.
6. **Regional cache hit rate is `1 - 1/nodes`:** Reaching Scion's 99% requires ~100 nodes per cache (verified in table 12).

## Sections 1–7 (commit `12e3199163ec`)

### 1. Repository build

| system | store | files | changesets on main | build time | changesets/s | stored |
| --- | --- | --- | --- | --- | --- | --- |
| git fast-import + repack | bare repo, one pack + bitmap | 100,000 | 20,010 | 24.5 s + 7.8 s repack | 818 | 128.2 MiB pack |
| nanoversion in-process | memory | 100,000 | 20,010 | 5.4 s | 3683 | 899,336 objects, 628.0 MiB |
| nanoversion over HTTP | nv-server serve --store memory | 100,000 | 20,010 | 26.4 s | 759 | server RSS 390.9 MiB, server CPU 22.3 s |

### 2. Land throughput (per-ref combiner)

| transport | agents | lands | lands/s | land p50 | land p99 | conflicts | contended | CAS retries | lands/day | vs Scion 30k/day | CPU per 1k lands | RSS |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| in-process memory, combiner | 1 | 14,680 | 2936 | 272 µs | 738 µs | 0 | 0 | 0 | 253,640,546 | 8455x | 331 ms | 1.2 GiB |
| in-process memory, combiner | 8 | 33,183 | 6635 | 941 µs | 6.4 ms | 2 | 0 | 0 | 573,252,341 | 19108x | 386 ms | 2.0 GiB |
| in-process memory, combiner | 32 | 28,669 | 5731 | 4.6 ms | 24.7 ms | 3 | 0 | 0 | 495,133,353 | 16504x | 434 ms | 2.9 GiB |
| in-process memory, combiner | 128 | 21,848 | 4349 | 26.9 ms | 58.2 ms | 15 | 0 | 0 | 375,732,620 | 12524x | 537 ms | 3.3 GiB |
| HTTP, 64 workers, combiner | 1 | 3,276 | 655 | 1.1 ms | 7.7 ms | 0 | 0 | 0 | 56,599,103 | 1887x | 1194 ms | 588.4 MiB |
| HTTP, 64 workers, combiner | 8 | 6,556 | 1310 | 4.1 ms | 25.9 ms | 2 | 0 | 0 | 113,195,818 | 3773x | 1039 ms | 698.3 MiB |
| HTTP, 64 workers, combiner | 32 | 6,747 | 1335 | 18.6 ms | 48.6 ms | 1 | 0 | 0 | 115,315,120 | 3844x | 1024 ms | 809.9 MiB |
| HTTP, 64 workers, combiner | 128 | 7,061 | 1400 | 39.3 ms | 77.2 ms | 5 | 0 | 0 | 120,943,793 | 4031x | 1183 ms | 1.0 GiB |

### 3. Rebase latency (3-file change over unrelated landed changes)

| upstream changes | nanoversion in-process | nanoversion over HTTP | git rebase (full clone, worktree) | git merge-tree + commit-tree (no worktree) | Scion 2.7 s / nanoversion HTTP | git rebase / nanoversion HTTP |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 75 µs | 179 µs | 862 ms | 22.1 ms | 15051x | 4806x |
| 100 | 78 µs | 179 µs | 531 ms | 19.3 ms | 15099x | 2970x |
| 1,000 | 87 µs | 189 µs | 882 ms | 21.5 ms | 14258x | 4657x |
| 10,000 | 84 µs | 198 µs | 2482 ms | 22.1 ms | 13623x | 12523x |

### 4. Commit cost vs history depth & repo size

| files | history depth | build | commit+land p50 | p99 | store gets/change | puts/change | bytes read/change | bytes written/change |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 100,000 | 1,000 | 1.5 s | 117 µs | 191 µs | 49.9 | 36.9 | 24.9 KiB | 20.6 KiB |
| 100,000 | 10,000 | 3.3 s | 143 µs | 226 µs | 54.3 | 38.3 | 28.5 KiB | 21.6 KiB |
| 100,000 | 100,000 | 34.8 s | 250 µs | 709 µs | 57.1 | 38.1 | 31.5 KiB | 21.6 KiB |
| 10,000 | 1,000 | 0.3 s | 122 µs | 233 µs | 49.7 | 36.8 | 22.6 KiB | 18.4 KiB |
| 1,000,000 | 1,000 | 19.8 s | 187 µs | 536 µs | 54.3 | 41.3 | 29.6 KiB | 25.2 KiB |

### 5a. Checkout through server <- cache <- daemon vs git daemon

| system | checkout | wall | files | objects to client | bytes to client | upstream traffic and CPU per tier | server-side CPU | client CPU | server peak RSS |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| nanoversion | sparse, cold tiers (t00/) | 598 ms | 6,250 | 6,810 | 11.8 MiB | cache->daemon 3.8 MiB, server->cache 3.8 MiB; CPU serve 20.0 ms, cache 80.0 ms, daemon 110 ms | 210 ms | 330 ms | 1.0 GiB |
| nanoversion | sparse, warm daemon (t00/) | 263 ms | 6,250 | 6,810 | 11.8 MiB | cache->daemon 0 B, server->cache 0 B; CPU serve 0 µs, cache 0 µs, daemon 20.0 ms | 20.0 ms | 250 ms | 1.0 GiB |
| nanoversion | full, cold tiers | 9145 ms | 100,000 | 109,119 | 189.0 MiB | cache->daemon 59.2 MiB, server->cache 59.2 MiB; CPU serve 350 ms, cache 1510 ms, daemon 1630 ms | 3490 ms | 4630 ms | 1.1 GiB |
| nanoversion | full, warm daemon | 4707 ms | 100,000 | 109,119 | 189.0 MiB | cache->daemon 0 B, server->cache 0 B; CPU serve 0 µs, cache 0 µs, daemon 180 ms | 180 ms | 4260 ms | 1.1 GiB |
| nanoversion | none: CI diff of head vs merge base via API | 7.9 ms | 3 | 4 | 6.0 KiB | merge base + diff API, blobs via daemon | 10.0 ms | 0 µs | 1.1 GiB |
| git | full (git clone) | 8721 ms | 100,000 | 509,884 | 128.2 MiB | none (no cache tier) | 620 ms | 9390 ms | 148.2 MiB |
| git | sparse (--filter=blob:none --sparse, t00/) | 3665 ms | 6,250 | 355,679 | 24.5 MiB | none (no cache tier) | 290 ms | 3530 ms | 148.4 MiB |
| git | none: --depth 2 --filter=blob:none --no-checkout + git diff HEAD~1 | 1126 ms | 0 | 9,138 | 2.8 MiB | none (no cache tier) | 830 ms | 240 ms | 165.9 MiB |

### 5b. Cache hit rate per tier (8 nodes x 12 rounds)

| tier | instances | hits (all rounds) | misses | hit rate (all rounds) | hit rate after the cold round |
| --- | --- | --- | --- | --- | --- |
| daemon (per node) | 8 | 599,192 | 54,664 | 91.64% | 99.97% |
| cache (regional) | 1 | 47,839 | 6,833 | 87.50% | 87.50% |

### 6. Agent loop time per change (8 agents x 10 changes)

| system | agents | changes | per change p50 | p99 | sync / pull | read+edit | commit | land / push | push retries | gave up | changes/s | server CPU per change |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| nanoversion (nv sync, edit, nv commit, nv land) | 8 | 80 | 319 ms | 408 ms | 88.3 ms | 184 µs | 109 ms | 122 ms | 0 | 0 | 23.5 | 2.4 ms |
| git (pull --rebase, edit, commit, push + retry) | 8 | 76 | 3178 ms | 82.9 s | 1306 ms | 16.3 ms | 771 ms | 5181 ms | 178 | 4 | 0.3 | 357 ms |

### 7. Server resources

| work | nanoversion server-side CPU | git server-side CPU | git / nanoversion | nanoversion server RSS | git server peak RSS |
| --- | --- | --- | --- | --- | --- |
| 1,000 lands over HTTP (8 agents) | 1039 ms | n/a | n/a | 698.3 MiB | n/a |
| one full checkout (cold tiers) | 3490 ms | 620 ms | 0.2x | serve 1.1 GiB, cache 105.0 MiB, daemon 40.4 MiB | 148.2 MiB |
| one full checkout (warm daemon) | 180 ms | 620 ms | 3.4x | serve 1.1 GiB, cache 105.0 MiB, daemon 40.4 MiB | 148.2 MiB |
| one sparse checkout (warm daemon) | 20.0 ms | 290 ms | 14x | serve 1.1 GiB, cache 105.0 MiB, daemon 40.4 MiB | 148.4 MiB |
| one CI diff without a checkout | 10.0 ms | 830 ms | 83x | serve 1.1 GiB, cache 105.0 MiB, daemon 40.4 MiB | 165.9 MiB |
| 1,000 agent changes (8 agents, full loop) | 2375 ms | 357.4 s | 150x | serve 1.1 GiB | see checkout rows |

## Sections 8–10: 10M files & 1M changesets (commit `a538c5a`)

### 8. Scale build on durable `log:` store

| files | changesets | import | import files/s | history | history changesets/s | objects | on disk | index in memory | process RSS (peak) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 10,000,000 | 1,002,200 | 187.2 s | 53423 | 1903.2 s | 525 | 56,596,932 | 60.9 GiB | 2.0 GiB | 2.2 GiB (3.2 GiB) |

### 9. Scale: commit+land cost as history grows (durable `log:`, 2 fsyncs/land)

| files | history depth | changesets in repo | commit+land p50 | p99 | store gets/change | puts/change | bytes read/change | bytes written/change |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 10,000,000 | 1,000 | 2,000 | 1.9 ms | 7.0 ms | 56.7 | 42.9 | 42.4 KiB | 37.5 KiB |
| 10,000,000 | 10,000 | 11,200 | 1.9 ms | 4.2 ms | 58.1 | 42.1 | 44.0 KiB | 37.1 KiB |
| 10,000,000 | 100,000 | 101,400 | 1.9 ms | 4.5 ms | 62.4 | 43.4 | 48.3 KiB | 38.3 KiB |
| 10,000,000 | 300,000 | 301,600 | 3.1 ms | 11.5 ms | 65.0 | 44.0 | 51.2 KiB | 39.1 KiB |
| 10,000,000 | 600,000 | 601,800 | 2.0 ms | 7.5 ms | 64.6 | 42.6 | 51.1 KiB | 37.7 KiB |
| 10,000,000 | 1,000,000 | 1,002,000 | 2.4 ms | 7.3 ms | 63.1 | 41.1 | 50.0 KiB | 36.5 KiB |

### 10. Scale: queries over the whole history (1,000 to 1,000,000 changesets)

| history depth | query | first run (from disk) | repeat (median of 5) | store gets (first) | result |
| --- | --- | --- | --- | --- | --- |
| 1,000 | `is_ancestor(first import, head)` | 11 µs | 4 µs | 7 | true |
| 1,000 | `merge_base(head, branch off first import)` | 6 µs | 4 µs | 8 | first import |
| 1,000 | history of hot file (`t00/a0/b0/c0/e2/f3.rs`) | 549 µs | 400 µs | 192 | 24 changes |
| 1,000 | blame of hot file | 1.7 ms | 15 µs | 408 | 28 ranges |
| 1,000 | sparse read of `t00/a0/b0/` | 339 ms | 25.0 ms | 10,586 | 9,775 files, 18.0 MiB |
| 1,000 | CI diff (`merge_base` + `diff`) | 26 µs | 7 µs | 8 | 1 changed path |
| 1,000 | read one file at head | 31 µs | 16 µs | 10 | 1.6 KiB |
| 10,000 | `is_ancestor` / `merge_base` / CI diff | 17 µs / 7 µs / 22 µs | 5 µs / 5 µs / 8 µs | 8 / 9 / 8 | true / first / 1 path |
| 10,000 | hot file history / blame | 19.8 ms / 20.1 ms | 3.7 ms / 18 µs | 1,648 / 3,110 | 206 changes / 39 ranges |
| 100,000 | `is_ancestor` / `merge_base` / CI diff | 30 µs / 10 µs / 23 µs | 7 µs / 8 µs / 7 µs | 12 / 13 / 8 | true / first / 1 path |
| 100,000 | hot file history / blame | 584 ms / 623 ms | 64.0 ms / 15 µs | 18,752 / 36,362 | 2,344 changes / 39 ranges |
| 300,000 | `is_ancestor` / `merge_base` / CI diff | 1.4 ms / 10 µs / 26 µs | 8 µs / 8 µs / 7 µs | 12 / 13 / 8 | true / first / 1 path |
| 300,000 | hot file history / blame | 4404 ms / 2137 ms | 210 ms / 15 µs | 56,576 / 80,392 | 7,072 changes / 39 ranges |
| 600,000 | `is_ancestor` / `merge_base` / CI diff | 1.4 ms / 12 µs / 516 µs | 8 µs / 9 µs / 8 µs | 13 / 14 / 8 | true / first / 1 path |
| 600,000 | hot file history / blame | 5762 ms / 3547 ms | 316 ms / 16 µs | 80,000 / 115,667 | 10,000 cap / 39 ranges |
| 1,000,000 | `is_ancestor(first import, head)` | 1.6 ms | 12 µs | 14 | true |
| 1,000,000 | `merge_base(head, branch off first import)` | 17 µs | 13 µs | 15 | first import |
| 1,000,000 | history of hot file (capped at `history_entries_max`) | 5485 ms | 294 ms | 80,000 | 10,000 changes |
| 1,000,000 | blame of hot file | 4435 ms | 15 µs | 157,164 | 39 ranges |
| 1,000,000 | sparse read of `t00/a0/b0/` | 667 ms | 25.2 ms | 10,586 | 9,775 files, 18.0 MiB |
| 1,000,000 | CI diff (`merge_base` + `diff`) | 29 µs | 8 µs | 8 | 1 changed path |
| 1,000,000 | read one file at head | 748 µs | 17 µs | 10 | 1.6 KiB |

## Section 11: Horizontal fleet over one `log:` store (commit `f19e1c2`)

| servers | agents | workload | operations | ops/s | p50 | p99 | contended | conflicts | CPU / 1k ops | max server RSS |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 128 | land on main (owner) | 7,613 | 1509 | 78.7 ms | 144 ms | 0 | 5 | 1342 ms | 207.7 MiB |
| 1 | 128 | land on 64 refs (owner) | 6,645 | 1317 | 76.9 ms | 434 ms | 0 | 0 | 2005 ms | 339.1 MiB |
| 1 | 128 | reads (blob GET / diff / merge_base) | 303,093 | 60506 | 951 µs | 25.7 ms | n/a | n/a | 49.0 ms | 350.5 MiB |
| 1 | 1024 | land on main (owner) | 8,076 | 1470 | 629 ms | 970 ms | 0 | 47 | 1284 ms | 473.4 MiB |
| 1 | 1024 | land on 64 refs (owner) | 8,217 | 1557 | 625 ms | 1144 ms | 0 | 0 | 2012 ms | 622.2 MiB |
| 1 | 1024 | reads (blob GET / diff / merge_base) | 190,998 | 37722 | 4.2 ms | 340 ms | n/a | n/a | 72.4 ms | 629.0 MiB |
| 2 | 128 | land on main / 64 refs / reads | 2,461 / 4,290 / 237,710 | 479 / 843 / 47189 | 249 ms / 119 ms / 1.2 ms | 435 ms / 527 ms / 30.5 ms | 0 | 2 / 0 / n/a | 1682 / 2422 / 60.6 ms | 282.8 MiB |
| 2 | 1024 | land on main / 64 refs / reads | 3,381 / 5,952 / 195,280 | 573 / 1095 / 38153 | 1733 ms / 845 ms / 5.5 ms | 2709 ms / 1742 ms / 417 ms | 0 | 20 / 0 / n/a | 1668 / 2367 / 71.8 ms | 464.6 MiB |
| 4 | 128 | land on main / 64 refs / reads | 4,227 / 4,609 / 240,353 | 827 / 906 / 47956 | 152 ms / 108 ms / 1.5 ms | 184 ms / 458 ms / 25.3 ms | 0 | 2 / 0 / n/a | 1912 / 3090 / 64.4 ms | 261.4 MiB |
| 4 | 1024 | land on main / 64 refs / reads | 4,084 / 7,014 / 204,701 | 698 / 1336 / 40490 | 1387 ms / 650 ms / 8.2 ms | 1939 ms / 1724 ms / 366 ms | 0 | 11 / 0 / n/a | 2997 / 2799 / 70.9 ms | 484.3 MiB |

## Section 12: Tier fan-out (100 daemons behind 1 cache, commit `a538c5a`)

| daemons behind 1 cache | tier | requests (all rounds) | misses | hit rate (all rounds) | hit rate after cold round | bytes from upstream | warm sparse fetch p50 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 32 | daemon (32) | 871,808 | 218,592 | 74.93% | 99.90% | 121.9 MiB | 415 ms |
| 32 | cache (regional, 1) | 218,592 | 6,831 | 96.88% | 96.88% | 3.8 MiB | 415 ms |
| 32 | authoritative server | 6,832 | n/a | n/a | n/a | n/a | 415 ms |
| 100 | daemon (100) | 2,724,400 | 681,400 | 74.99% | 99.99% | 380.3 MiB | 1383 ms |
| 100 | cache (regional, 1) | 681,400 | 6,814 | 99.00% | 99.00% | 3.8 MiB | 1383 ms |
| 100 | authoritative server | 6,815 | n/a | n/a | n/a | n/a | 1383 ms |

## Edge: Cloudflare Workers DO combiner (`workers/bench/lands.ts`)

| agents | lands | lands/s | per land | calls per batch | store rounds per batch | refused | objects put per land |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 2,000 | 3,108 | 322 µs | 1 | 0 | 0 | 16 |
| 128 | 20,480 | 594 | 1.7 ms | 128 | 2.0 | 0 | 28.9 |
