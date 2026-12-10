# nanoversion

Version control for agent swarms, after Anthropic's Scion: the server commits, rebases, merges and lands; clients fetch only the trees and blobs they ask for; the repository lives in any object store (a directory, S3, Postgres, memory). Rust, std only, TigerStyle, tested by a deterministic simulator.

docs/DESIGN.md has the design and the numbers it is measured against. [docs/BRIDGE.md](docs/BRIDGE.md) and [sdk/bridge/](sdk/bridge/) provide a zero-dependency TypeScript/Bun SDK for rolling your own Nanoversion <-> GitHub bridge in GitHub Actions CI. AGENTS.md has how to work here. [site/](site/README.md) has the static documentation site and design system ([site/ds/](site/ds/index.html)).

## CLI

Install `nv` and `nv-server` with `curl -fsSL https://nanoversion.nanocode.xyz/install.sh | sh` or build from source (`cargo build --release -p nv -p nv-server`).

- Working copy: `init`, `clone`, `status`, `diff`, `commit`, `land` (supports one-shot `-m`), `sync`, `switch`, `reset` (respects `.gitignore` and `.nvignore`).
- Checkout-free & server-native (`--server URL` or `NV_SERVER`): `write` (`--put`, `--exec`, `--link`, `--delete`, or stdin), `ls`, `cat`, `show`, `diff FROM [TO] [--stat]`, `log`, `blame`, `refs`, `branch`, `cas`, `merge-base`, `is-ancestor`, `rebase`, `merge`, `info`. Pass `--json` for machine-readable output.

```
scripts/check
```

## Measured

Scion is Anthropic's source control for agent swarms, and "The bar" in docs/DESIGN.md lists the numbers Anthropic reports for it. `bin/nanoversion-bench` measures each of those rows on nanoversion, and on git where git applies, with the same seeded workload for both: 100,000 files of about 2 KB, then 10,000 changesets (nanoversion's commits) on main of 1 to 5 files each, fed to nanoversion and to `git fast-import`. To land is to rebase a change onto main on the server and move main with one compare-and-swap; an agent is one thread or process doing that in a loop. Checkouts go through three tiers that answer the same object requests: the authoritative server, a regional cache, and a daemon on each node; a tier's cold round is its first, when it has nothing cached. Three more sections take it past that workload: `scale` builds and queries a repository of 10,000,000 files and 1,000,000 changesets, `fleet` runs 1, 2 and 4 authoritative servers over one store under 128 and 1,024 agents, and `fanout` puts one regional cache in front of 32 and 100 node daemons.

Measured on commits 12e3199 (sections 1 to 7), f19e1c2 (section 11) and a538c5a (sections 8 to 10 and 12), on one machine: 4 cores of an AMD EPYC 9554, 30 GiB RAM, Linux 6.18, everything over loopback. The machine was shared with four other agents building and benchmarking at the same time and restarted six times under that load, so absolute rates here are lower and noisier than on an idle machine (land throughput over HTTP in particular: CPU per land is unchanged from the previous measurement, wall-clock rate is not). Large stores live on the local ext4 disk; the virtiofs root costs 1.6 ms per file created and fsynced.

```
cargo build --release --workspace
sudo sysctl -w net.netfilter.nf_conntrack_max=262144 net.core.somaxconn=8192 net.ipv4.tcp_max_syn_backlog=16384
sudo prlimit --pid $$ --nproc=200000:200000
nice -n 19 target/release/nanoversion-bench --markdown --sizes 10000,100000,1000000
nice -n 19 target/release/nanoversion-bench --markdown --sections fleet --fleet-servers 1,2,4 --fleet-agents 128,1024
nice -n 19 target/release/nanoversion-bench --markdown --sections fanout --fanout-daemons 32,100
nice -n 19 target/release/nanoversion-bench --markdown --sections scale --scale-files 10000000 --scale-history 1000000 \
  --scale-checkpoints 1000,10000,100000,300000,600000,1000000 --scale-store log:/tmp/scale/big
```

`--sizes` adds commit-cost rows at 10,000 and 1,000,000 files; `--help` lists the other knobs. The conntrack, backlog and process limits matter on small VMs: with a conntrack table of 1,024 entries loopback SYNs are dropped under connection churn, and 1,024 agents against four servers need about 9,500 threads. The default sections take about 11 minutes here, fleet 2, fanout 2.5, and scale 3 minutes to import 10,000,000 files and 32 more to reach 1,000,000 changesets (`--framed` stores a third of the bytes and builds about 2.5x slower).

### Live production & 96-core measurements (85613e2)

Measured on commit `85613e2` with full denominators (every attempted request counted; failures and conflicts listed beside throughput).

**Live Cloudflare Worker + Durable Objects (`https://nanoversion.nanocode.xyz`, 128 lanes):**

| workload | passed / attempted | throughput | latency (full run) | latency (steady-state) | notes |
| --- | --- | --- | --- | --- | --- |
| Single hot ref (`512` agents x `40` lands, WS) | `20,480 / 20,480` (200 OK) | `3,959 lands/s` | `p50 111.7 ms`, `p99 229.7 ms` | `p50 111.5 ms`, `p99 229.7 ms` | `0` failed batches, `0` direct R2 packs, `$0.0166/M` excl. CPU/GB-s |
| Single hot ref (`1,024` agents x `20` lands, WS, 1k seed files) | `20,000 / 20,480` (`480` path 409s) | `4,147 lands/s` | `p50 225.2 ms`, `p99 471.3 ms` | `p50 225.2 ms`, `p99 471.4 ms` | `0` disconnects, `0` failed batches, `$0.0131/M` excl. CPU/GB-s |
| Multi-ref (`2,048` agents x `256` refs x `20` lands, WS, 8 workers) | `40,960 / 40,960` (200 OK) | `9,728 lands/s` | `p50 26.7 ms`, `p99 2,968 ms` | `p50 26.3 ms`, `p99 41.8 ms` | Full-run p99 reflects cold boot of 128 DOs; `0` failed batches |
| Edge pack checkout cold-herd (`2,000` x `1,001` files, `64` parallel) | `2,000 / 2,000` | `532,303 files/s` (`49.5 MB/s`) | `p50 102 ms`, `p99 360 ms` | -- | `99.4%` edge cache hit (`1,988` edge / `12` store) |
| Edge SSR UI (`/`, `/{repo}/live`) | -- | -- | Keep-alive TTFB `17.0-17.2 ms` p50 | Mobile 4x CPU / 150 ms RTT: `/live` `248 ms` LCP, `/` `472 ms` cold / `64 ms` warm | `4.89 KB gz` client JS, `3.48 KB gz` full CSS (pruned per response), shared immutable diff CSS |

**Quiet 96-core bare metal (`Intel Xeon Platinum 8488C`, 188 GiB RAM, real PostgreSQL 16 `synchronous_commit=on`, local ext4):**

| workload | throughput / size | latency / time | failures / caveats |
| --- | --- | --- | --- |
| PG 16 hot ref (`1` server, `128` agents, 100k files) | `7,979 lands/s` (`79,895` lands) | `p50 14.3 ms`, `p99 37.8 ms` | `57` conflicts, `0` refused, `0` retries |
| PG 16 hot ref (`1` server, `1,024` agents, 100k files) | `13,086 lands/s` (`131,434` lands) | `p50 37.0 ms`, `p99 196 ms` | `662` conflicts, `0` refused, `0` retries |
| PG 16 `team:256` (`1` server, `1,024` / `8,192` agents, 100k files) | `5,557 /s` / `5,113 /s` | `p50 24.6 ms` (`p99 334 ms`) / `p50 384 ms` (`p99 832 ms`) | `2` / `6` conflicts, `0` refused, `0` missing trees |
| PG 16 reads (`8` servers, `1,024` agents, `NV_READ_PIPELINE=1` unpipelined) | `5,251,675 ops/s` (`42.0M` ops) | `p50 120 us`, `p99 2.1 ms` | `0` refused, `11.3 MiB` RSS |
| PG 16 reads (`8` servers, `1,024` agents, `NV_READ_PIPELINE=16` pipelined) | `32,838,134 ops/s` (`262.8M` ops) | `p50 383 us`, `p99 2.5 ms` | `0` refused, `13.6 MiB` RSS, `1.3 ms` server CPU / 1k ops |
| 100k-file full cold clone (default combiner on, ext4) | `69,914 files/s` (`31.4 MiB` wire) | `1,430 ms` full cold, `32.3 ms` sparse warm (`6,250` files) | `4/4` checkout rows passed |
| 100k-file + 20k-changeset `log:` store (`--framed` vs raw) | `61.4 MiB` (`62.2 MiB` end) vs `657.0 MiB` raw (`128.2 MiB` git pack) | `7.4 s` framed vs `6.4 s` raw (`1.16x` wall) | Includes AVX-512 row-lane BLAKE3 (`563c2f3`) and 256 KiB solid blocks (`16558f0`) |
| Single `nv-server` keep-alive connection capacity (`1bc03c4`) | `1,000,000 / 1,000,000` connections | `343,597` live `/v1/health` probes/s at `30 us` p99 while holding 1M open | `167.8 B/conn` RSS (`168.8 MiB` total, `96` threads) |

### This wave against the previous measurement

| | previous (cfc0e67) | now |
| --- | --- | --- |
| Largest repository built and queried | 100,000 files with 100,000 changesets of history; 1,000,000 files with 1,000 | 10,000,000 files with 1,002,200 changesets on a durable log: store (60.9 GiB raw, 56.6 million objects, 2.0 GiB of index in memory, 2.2 GiB process RSS) |
| Commit+land cost at the deepest point | 210 µs p50, 57.1 store reads per change at 100,000 changesets (memory store) | 2.4 ms p50 with two fsyncs per land, 63.1 store reads per change at 1,000,000 changesets on 10,000,000 files |
| is_ancestor and merge_base over the whole history | not measured | is_ancestor 12 µs (1.6 ms from disk), merge_base 13 µs, CI diff 8 µs over 1,000,000 changesets |
| One hot ref, 128 agents over HTTP | 2,253 lands/s, 681 Contended, 33,452 CAS retries (memory store) | 1,509 lands/s on a durable log: store, 0 Contended, 0 retries (land combiner; machine shared) |
| Agents on one ref | up to 128 | 1,024: 1,470 lands/s, 0 Contended |
| Authoritative servers over one store | 1 | 1, 2 and 4 nv-server processes over one log: store; no aggregate gain on these 4 shared cores (see bottlenecks) |
| nv-server serve RSS | 3.9 GiB (the memory store holds the repository) | 208 to 629 MiB over log: with 128 to 1,024 agents |
| Full checkout, bytes from the authoritative server | 187.9 MiB raw objects | 59.2 MiB of frames; git's pack is 128.2 MiB |
| Node daemon CPU, cold full checkout | 3.5 s (a file per object) | 1.6 s (segment files) |
| Regional cache hit rate | 87.5% with 8 nodes | 99.00% with 100 nodes, 96.88% with 32; node daemons 99.99% |

### Against Scion's bar

| Scion's bar | Scion | nanoversion here | git here, same workload |
| --- | --- | --- | --- |
| Changes merged per day | 30,000+ | one ref: 6,635 lands/s in-process (8 agents), 1,509/s over HTTP on a durable log: store with 128 agents and 1,470/s with 1,024, none Contended: 127 million a day | 8 agents pushing to one branch land 0.3 changes/s; 4 of 80 changes gave up after 30 rejected pushes |
| Developer rebase | 2.7 s | 198 µs over HTTP for a 3-file change over 10,000 upstream changes, flat from 1 to 10,000 | `git rebase` 2.5 s in a full clone; `git merge-tree` + `commit-tree` 22 ms |
| Agent source control time per change | 3.7 min, from 34 min (9.2x) | 319 ms p50 (sync, edit, commit, land through the nv CLI) | 3,178 ms p50, 82.9 s p99: 10x |
| CI checkout time | seconds, from minutes | CI diff of head against its merge base via API: 7.9 ms, 6.0 KiB; sparse checkout of 6,250 files: 263 ms warm; at 10,000,000 files and 1,000,000 changesets, merge base + diff 8 µs warm, 29 µs first | depth-2 partial clone + `git diff`: 1,126 ms, 2.8 MiB; partial sparse clone: 3.7 s |
| Cache hit rate per tier | over 99% | per-node daemon 99.97% after its cold round; regional cache 99.00% with 100 nodes behind it (96.9% with 32, 87.5% with 8) | no cache tier |
| Infrastructure CPU and memory | 200x less than git mirrors | agent loop: 2.4 s of server CPU per 1,000 changes, 150x less than git; full checkout: 3.5 s cold across three tiers, 0.18 s with a warm daemon against git's 0.62 s | 357 s per 1,000 agent changes; 0.62 s per full clone |
| Commit cost | scales with the change | 49.9 store reads per change at 1,000 changesets of history on 100,000 files, 57.1 at 100,000; at 10,000,000 files 56.7 at 1,000 changesets and 63.1 at 1,000,000, commit+land 2.4 ms p50 with durable writes | git has no server-side commit to compare |

Not measured here: naive git traffic avoided and CI capacity freed, which need a fleet.

### Where git wins

- **Full checkout, server CPU when cold:** git upload-pack with a bitmap spends 0.62 s; the three tiers spend 3.5 s cold (serve 0.35 s, cache 1.5 s, daemon 1.6 s), most of it framing, verifying and storing 109,119 objects one by one. With a warm daemon nanoversion spends 0.18 s, below git.
- **Cold full checkout, wall time:** 8.7 s for git, 9.1 s for nanoversion (4.7 s once the node's daemon is warm).
- **Storage:** git's pack for the 100,000-file repository with 20,010 changesets is 128.2 MiB. nanoversion keeps derived data git does not (content trees, history trees, ancestry): 628 MiB of raw objects, and 214 MiB through FramedStore (compressed frames, trained dictionary, tree deltas) on a log: store for 100,000 files and 20,000 changesets of the scale workload, 1.7x git's pack. At 10,000,000 files and 1,000,000 changesets the raw log: store holds 60.9 GiB.
- **Write path CPU:** framing every object with the trained dictionary costs CPU on each put: building the 100,000-file repository through nv-server took 26.4 s against 6.4 s raw.

### Bottlenecks seen

1. **More servers do not add throughput on four shared cores.** In table 11 one server lands 1,509/s on the hot ref and serves 60,506 reads/s to 128 agents; with 2 and 4 servers the totals are lower, because the agent threads and every server share the same 4 cores (and other agents' runs), and server CPU per 1,000 lands rises from 1.3 s with one server to 1.9 to 3.0 s with four. Part of that is the log store's refresh: every get that misses, including the existence check in each put, stats the segment directory and every peer's unsealed tail, and with N writers there are N - 1 tails. Showing linear scaling needs servers on separate machines and a cheaper refresh (a shared change counter, or skipping it for derived data).
2. **One ref is one lane.** The land combiner removed Contended (0 at 128 and 1,024 agents, against 681 before) and CAS retries, but one ref's lands go through one lane thread in one process: about 1,500 lands/s here, with p50 latency growing with the queue (79 ms at 128 agents, 629 ms at 1,024).
3. **Thread per connection.** nv-server's HTTP server gives each connection a worker thread, so 1,024 agents with two connections each need 2,112 workers per server.
4. **History of a very hot file is linear in its changes.** At 1,000,000 changesets, the history of a file changed more than 10,000 times stops at the history_entries_max bound of 10,000 entries after 5.5 s from disk (294 ms warm, 8 store reads per entry). Blame is computed once per change and stored: 4.4 s the first time, 15 µs after.
5. **Commit cost is flat, not constant:** store reads per change rise from 56.7 at 1,000 changesets to 62.4 at 100,000 (skip-list ancestry, deeper history trees) and stay between 62 and 65 up to 1,000,000; puts stay at 41 to 44 and commit+land at 1.9 to 3.1 ms p50 with two fsyncs.
6. **The regional cache's hit rate is 1 - 1/nodes** by construction: it misses once per new object. Scion's "over 99%" needs about 100 nodes per cache, which table 12 shows.

These are single-machine, loopback numbers on a synthetic repository on a shared machine. They show how cost scales, not production capacity.

### Full tables

Measured on commit 12e3199163ec with `nanoversion-bench --markdown --sizes 10000,100000,1000000 --work /tmp/scale/main` on 4 cores (nproc), AMD EPYC 9554 64-Core Processor, 30 GiB RAM, Linux 6.18.56, in 675 s.

#### 1. Repository build

| system | store | files | changesets on main | build time | changesets/s | stored |
| --- | --- | --- | --- | --- | --- | --- |
| git fast-import + repack | bare repo, one pack + bitmap | 100,000 | 20,010 | 24.5 s + 7.8 s repack | 818 | 128.2 MiB pack |
| nanoversion in-process | memory | 100,000 | 20,010 | 5.4 s | 3683 | 899,336 objects, 628.0 MiB |
| nanoversion over HTTP | nv-server serve --store memory | 100,000 | 20,010 | 26.4 s | 759 | server RSS 390.9 MiB, server CPU 22.3 s |

Synthetic monorepo, seed 1: 100,000 files of about 2 KB of text in directories 4 to 6 deep, imported in changesets of 10,000 files, then 10,000 main-line changesets of 1 to 5 files, then 10,000 more for the rebase section.

#### 2. Land throughput: agents committing on a stale base and landing on main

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

Each agent loops for 5 s: read 1 to 3 random files at its previous base (always stale by at least its own last land), rewrite one line in each, then commit and land in one call; the server rebases onto main and compare-and-swaps. Lands/day extrapolates the measured rate over 86,400 s. CPU is the whole bench process in-process, and nv-server serve over HTTP.

#### 3. Rebase of one 3-file change over unrelated landed changes

| upstream changes | nanoversion in-process | nanoversion over HTTP | git rebase (full clone, worktree) | git merge-tree + commit-tree (no worktree) | Scion 2.7 s / nanoversion HTTP | git rebase / nanoversion HTTP |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 75 µs | 179 µs | 862 ms | 22.1 ms | 15051x | 4806x |
| 100 | 78 µs | 179 µs | 531 ms | 19.3 ms | 15099x | 2970x |
| 1,000 | 87 µs | 189 µs | 882 ms | 21.5 ms | 14258x | 4657x |
| 10,000 | 84 µs | 198 µs | 2482 ms | 22.1 ms | 13623x | 12523x |

Median of 5 runs each. nanoversion rebases on the server (Repo::rebase: three-way per changed path, then stores the new changeset and its derived trees); the client does not move. git rebase runs in a full clone with the change checked out, so it includes moving the worktree across the upstream changes; git merge-tree + commit-tree is git's closest worktree-free equivalent. Setting up the git clone took 8.6 s and is not counted.

#### 4. Commit cost against history depth and repository size

| files | history depth | build | commit+land p50 | p99 | store gets/change | puts/change | bytes read/change | bytes written/change |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 100,000 | 1,000 | 1.5 s | 117 µs | 191 µs | 49.9 | 36.9 | 24.9 KiB | 20.6 KiB |
| 100,000 | 10,000 | 3.3 s | 143 µs | 226 µs | 54.3 | 38.3 | 28.5 KiB | 21.6 KiB |
| 100,000 | 100,000 | 34.8 s | 250 µs | 709 µs | 57.1 | 38.1 | 31.5 KiB | 21.6 KiB |
| 10,000 | 1,000 | 0.3 s | 122 µs | 233 µs | 49.7 | 36.8 | 22.6 KiB | 18.4 KiB |
| 1,000,000 | 1,000 | 19.8 s | 187 µs | 536 µs | 54.3 | 41.3 | 29.6 KiB | 25.2 KiB |

200 commit+land operations of 1 to 5 edited files on the head of main per row, in-process over memory wrapped in a counting store. Gets and puts per change stay flat while history and size grow: cost follows the change, as Scion requires.

#### 5a. Checkout through server ← cache ← daemon (nanoversion) and git daemon (git)

| system | checkout | wall | files | objects to client | bytes to client | upstream traffic and CPU per tier | server-side CPU | client CPU | server peak RSS |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| nanoversion | sparse, cold tiers (t00/) | 598 ms | 6,250 | 6,810 | 11.8 MiB | cache→daemon 3.8 MiB, server→cache 3.8 MiB; CPU serve 20.0 ms, cache 80.0 ms, daemon 110 ms | 210 ms | 330 ms | 1.0 GiB |
| nanoversion | sparse, warm daemon (t00/) | 263 ms | 6,250 | 6,810 | 11.8 MiB | cache→daemon 0 B, server→cache 0 B; CPU serve 0 µs, cache 0 µs, daemon 20.0 ms | 20.0 ms | 250 ms | 1.0 GiB |
| nanoversion | full, cold tiers | 9145 ms | 100,000 | 109,119 | 189.0 MiB | cache→daemon 59.2 MiB, server→cache 59.2 MiB; CPU serve 350 ms, cache 1510 ms, daemon 1630 ms | 3490 ms | 4630 ms | 1.1 GiB |
| nanoversion | full, warm daemon | 4707 ms | 100,000 | 109,119 | 189.0 MiB | cache→daemon 0 B, server→cache 0 B; CPU serve 0 µs, cache 0 µs, daemon 180 ms | 180 ms | 4260 ms | 1.1 GiB |
| nanoversion | none: CI diff of head vs merge base via API | 7.9 ms | 3 | 4 | 6.0 KiB | merge base + diff API, blobs via daemon | 10.0 ms | 0 µs | 1.1 GiB |
| git | full (git clone) | 8721 ms | 100,000 | 509,884 | 128.2 MiB | none (no cache tier) | 620 ms | 9390 ms | 148.2 MiB |
| git | sparse (--filter=blob:none --sparse, t00/) | 3665 ms | 6,250 | 355,679 | 24.5 MiB | none (no cache tier) | 290 ms | 3530 ms | 148.4 MiB |
| git | none: --depth 2 --filter=blob:none --no-checkout + git diff HEAD~1 | 1126 ms | 0 | 9,138 | 2.8 MiB | none (no cache tier) | 830 ms | 240 ms | 165.9 MiB |

Bytes to client: object payload the daemon served (nanoversion) or pack bytes received (git, which compresses and deltas). Server-side CPU: utime+stime of nv-server serve, cache and daemon, or of git daemon and the upload-pack and pack-objects it reaped, from /proc. Client CPU: the nv or git process and its children. Wall includes writing files.

#### 5b. Cache hit rate per tier

| tier | instances | hits (all rounds) | misses | hit rate (all rounds) | hit rate after the cold round |
| --- | --- | --- | --- | --- | --- |
| daemon (per node) | 8 | 599,192 | 54,664 | 91.64% | 99.97% |
| cache (regional) | 1 | 47,839 | 6,833 | 87.50% | 87.50% |

8 nodes each run a CI sparse checkout of t00/ at the head of main in each of 12 rounds, with 5 new lands before every round. Warm checkout p50 274 ms. Coalesced in-flight requests count as hits. A tier's hit rate after its cold round is 1 - new objects / requested objects, so it rises with the number of clients behind it.

#### 6. Agent source control time per change

| system | agents | changes | per change p50 | p99 | sync / pull | read+edit | commit | land / push | push retries | gave up | changes/s | server CPU per change |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| nanoversion (nv sync, edit, nv commit, nv land) | 8 | 80 | 319 ms | 408 ms | 88.3 ms | 184 µs | 109 ms | 122 ms | 0 | 0 | 23.5 | 2.4 ms |
| git (pull --rebase, edit, commit, push + retry) | 8 | 76 | 3178 ms | 82.9 s | 1306 ms | 16.3 ms | 771 ms | 5181 ms | 178 | 4 | 0.3 | 357 ms |

git / nanoversion per change at p50: 10.0x; Scion reports 34 min → 3.7 min (9.2x). Setup, not counted per change: 8 nanoversion sparse clones in 1401 ms, 8 git full clones in 81.1 s. Each agent edits files in its own top-level directory, so neither system sees content conflicts; git agents retry pushes rejected as non-fast-forward.

#### 7. Server resources for the same work

| work | nanoversion server-side CPU | git server-side CPU | git / nanoversion | nanoversion server RSS | git server peak RSS |
| --- | --- | --- | --- | --- | --- |
| 1,000 lands over HTTP (8 agents) | 1039 ms | n/a (see agent loop) | n/a | 698.3 MiB | n/a |
| one full checkout (cold tiers) | 3490 ms | 620 ms | 0.2x | serve 1.1 GiB, cache 105.0 MiB, daemon 40.4 MiB | 148.2 MiB |
| one full checkout (warm daemon) | 180 ms | 620 ms | 3.4x | serve 1.1 GiB, cache 105.0 MiB, daemon 40.4 MiB | 148.2 MiB |
| one sparse checkout (warm daemon) | 20.0 ms | 290 ms | 14x | serve 1.1 GiB, cache 105.0 MiB, daemon 40.4 MiB | 148.4 MiB |
| one CI diff without a checkout | 10.0 ms | 830 ms | 83x | serve 1.1 GiB, cache 105.0 MiB, daemon 40.4 MiB | 165.9 MiB |
| 1,000 agent changes (8 agents, full loop) | 2375 ms | 357.4 s | 150x | serve 1.1 GiB | see checkout rows |

git server peak RSS is sampled every 5 ms over git daemon's children. nanoversion's serve RSS includes the whole repository when the server runs over the memory store; over dir:, S3 or Postgres it holds none of it.

Measured with a binary built from commit a538c5a, `nanoversion-bench --markdown --sections scale --scale-files 10000000 --scale-history 1000000 --scale-checkpoints 1000,10000,100000,300000,600000,1000000 --scale-store log:/tmp/scale/big --work /tmp/scale/w` on 4 cores (nproc), AMD EPYC 9554 64-Core Processor, 30 GiB RAM, Linux 6.18.56, in 2090 s.

#### 8. Scale: building a large repository through Repo::commit

| files | changesets | import | import files/s | history | history changesets/s | objects | on disk | index in memory | process RSS (peak) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 10,000,000 | 1,002,200 | 187.2 s | 53423 | 1903.2 s | 525 | 56,596,932 | 60.9 GiB | 2.0 GiB | 2.2 GiB (3.2 GiB) |

Store log:/tmp/scale/big, seed 1: 10,000,000 files of about 2 KB imported 10,000 per changeset with blobs put from 2 threads, then 1,000,000 changesets of 1 to 5 files each, one in 8 picking one of 16 hot files. Every changeset goes through Repo::commit (validation, blob checks, content and history trees, ancestry); main moves by compare-and-swap every 1,000 changesets. The history rate includes the checkpoint measurements and shares the machine with other agents' runs.

#### 9. Scale: commit+land cost as history grows

| files | history depth | changesets in repo | commit+land p50 | p99 | store gets/change | puts/change | bytes read/change | bytes written/change |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 10,000,000 | 1,000 | 2,000 | 1.9 ms | 7.0 ms | 56.7 | 42.9 | 42.4 KiB | 37.5 KiB |
| 10,000,000 | 10,000 | 11,200 | 1.9 ms | 4.2 ms | 58.1 | 42.1 | 44.0 KiB | 37.1 KiB |
| 10,000,000 | 100,000 | 101,400 | 1.9 ms | 4.5 ms | 62.4 | 43.4 | 48.3 KiB | 38.3 KiB |
| 10,000,000 | 300,000 | 301,600 | 3.1 ms | 11.5 ms | 65.0 | 44.0 | 51.2 KiB | 39.1 KiB |
| 10,000,000 | 600,000 | 601,800 | 2.0 ms | 7.5 ms | 64.6 | 42.6 | 51.1 KiB | 37.7 KiB |
| 10,000,000 | 1,000,000 | 1,002,000 | 2.4 ms | 7.3 ms | 63.1 | 41.1 | 50.0 KiB | 36.5 KiB |

200 commit+land operations per row on the head of main, in-process over log:/tmp/scale/big with durable writes (each land fsyncs the segment and the ref).

#### 10. Scale: queries over the whole history at each checkpoint

| history depth | query | first run | repeat (median of 5) | store gets (first run) | result |
| --- | --- | --- | --- | --- | --- |
| 1,000 | is_ancestor(first import, head) | 11 µs | 4 µs | 7 | true |
| 1,000 | merge_base(head, a branch off the first import) | 6 µs | 4 µs | 8 | the first import |
| 1,000 | history of a hot file (t00/a0/b0/c0/e2/f3.rs) | 549 µs | 400 µs | 192 | 24 changes |
| 1,000 | blame of the same hot file | 1.7 ms | 15 µs | 408 | 28 ranges |
| 1,000 | sparse read of t00/a0/b0/ (trees and blobs) | 339 ms | 25.0 ms | 10,586 | 9,775 files, 18.0 MiB |
| 1,000 | CI diff: merge_base(head, CI change), then diff | 26 µs | 7 µs | 8 | 1 changed path |
| 1,000 | read one file at head | 31 µs | 16 µs | 10 | 1.6 KiB |
| 10,000 | is_ancestor(first import, head) | 17 µs | 5 µs | 8 | true |
| 10,000 | merge_base(head, a branch off the first import) | 7 µs | 5 µs | 9 | the first import |
| 10,000 | history of a hot file (t00/a0/b0/c0/e2/f3.rs) | 19.8 ms | 3.7 ms | 1,648 | 206 changes |
| 10,000 | blame of the same hot file | 20.1 ms | 18 µs | 3,110 | 39 ranges |
| 10,000 | sparse read of t00/a0/b0/ (trees and blobs) | 351 ms | 24.1 ms | 10,586 | 9,775 files, 18.0 MiB |
| 10,000 | CI diff: merge_base(head, CI change), then diff | 22 µs | 8 µs | 8 | 1 changed path |
| 10,000 | read one file at head | 370 µs | 17 µs | 10 | 1.6 KiB |
| 100,000 | is_ancestor(first import, head) | 30 µs | 7 µs | 12 | true |
| 100,000 | merge_base(head, a branch off the first import) | 10 µs | 8 µs | 13 | the first import |
| 100,000 | history of a hot file (t00/a0/b0/c0/e2/f3.rs) | 584 ms | 64.0 ms | 18,752 | 2,344 changes |
| 100,000 | blame of the same hot file | 623 ms | 15 µs | 36,362 | 39 ranges |
| 100,000 | sparse read of t00/a0/b0/ (trees and blobs) | 366 ms | 24.4 ms | 10,586 | 9,775 files, 18.0 MiB |
| 100,000 | CI diff: merge_base(head, CI change), then diff | 23 µs | 7 µs | 8 | 1 changed path |
| 100,000 | read one file at head | 391 µs | 17 µs | 10 | 1.6 KiB |
| 300,000 | is_ancestor(first import, head) | 1.4 ms | 8 µs | 12 | true |
| 300,000 | merge_base(head, a branch off the first import) | 10 µs | 8 µs | 13 | the first import |
| 300,000 | history of a hot file (t00/a0/b0/c0/e2/f3.rs) | 4404 ms | 210 ms | 56,576 | 7,072 changes |
| 300,000 | blame of the same hot file | 2137 ms | 15 µs | 80,392 | 39 ranges |
| 300,000 | sparse read of t00/a0/b0/ (trees and blobs) | 473 ms | 23.6 ms | 10,586 | 9,775 files, 18.0 MiB |
| 300,000 | CI diff: merge_base(head, CI change), then diff | 26 µs | 7 µs | 8 | 1 changed path |
| 300,000 | read one file at head | 697 µs | 17 µs | 10 | 1.6 KiB |
| 600,000 | is_ancestor(first import, head) | 1.4 ms | 8 µs | 13 | true |
| 600,000 | merge_base(head, a branch off the first import) | 12 µs | 9 µs | 14 | the first import |
| 600,000 | history of a hot file (t00/a0/b0/c0/e2/f3.rs) | 5762 ms | 316 ms | 80,000 | 10,000 changes |
| 600,000 | blame of the same hot file | 3547 ms | 16 µs | 115,667 | 39 ranges |
| 600,000 | sparse read of t00/a0/b0/ (trees and blobs) | 594 ms | 27.2 ms | 10,586 | 9,775 files, 18.0 MiB |
| 600,000 | CI diff: merge_base(head, CI change), then diff | 516 µs | 8 µs | 8 | 1 changed path |
| 600,000 | read one file at head | 895 µs | 16 µs | 10 | 1.6 KiB |
| 1,000,000 | is_ancestor(first import, head) | 1.6 ms | 12 µs | 14 | true |
| 1,000,000 | merge_base(head, a branch off the first import) | 17 µs | 13 µs | 15 | the first import |
| 1,000,000 | history of a hot file (t00/a0/b0/c0/e2/f3.rs) | 5485 ms | 294 ms | 80,000 | 10,000 changes |
| 1,000,000 | blame of the same hot file | 4435 ms | 15 µs | 157,164 | 39 ranges |
| 1,000,000 | sparse read of t00/a0/b0/ (trees and blobs) | 667 ms | 25.2 ms | 10,586 | 9,775 files, 18.0 MiB |
| 1,000,000 | CI diff: merge_base(head, CI change), then diff | 29 µs | 8 µs | 8 | 1 changed path |
| 1,000,000 | read one file at head | 748 µs | 17 µs | 10 | 1.6 KiB |

In-process over log:/tmp/scale/big, right after the commit+land row at the same depth, on the head of main. First runs read from disk: during this run the page cache was dropped (`sync; echo 1 > /proc/sys/vm/drop_caches`) whenever it passed 4 GiB, to keep this shared VM's memory in bounds. The history of the hot file stops at the history_entries_max bound of 10,000 entries from 600,000 changesets on.

Measured on commit f19e1c2:

#### 11. Horizontal: N authoritative servers over one log store

| servers | agents | workload | operations | operations/s | p50 | p99 | contended | conflicts | server CPU per 1k operations | largest server RSS |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 128 | land on main, routed to its owner | 7,613 | 1509 | 78.7 ms | 144 ms | 0 | 5 | 1342 ms | 207.7 MiB |
| 1 | 128 | land on 64 refs, each routed to its owner | 6,645 | 1317 | 76.9 ms | 434 ms | 0 | 0 | 2005 ms | 339.1 MiB |
| 1 | 128 | reads, round robin: blob GET 20174/s, diff 20168/s, merge_base 20164/s | 303,093 | 60506 | 951 µs | 25.7 ms | n/a | n/a | 49.0 ms | 350.5 MiB |
| 1 | 1024 | land on main, routed to its owner | 8,076 | 1470 | 629 ms | 970 ms | 0 | 47 | 1284 ms | 473.4 MiB |
| 1 | 1024 | land on 64 refs, each routed to its owner | 8,217 | 1557 | 625 ms | 1144 ms | 0 | 0 | 2012 ms | 622.2 MiB |
| 1 | 1024 | reads, round robin: blob GET 12627/s, diff 12600/s, merge_base 12495/s | 190,998 | 37722 | 4.2 ms | 340 ms | n/a | n/a | 72.4 ms | 629.0 MiB |
| 2 | 128 | land on main, routed to its owner | 2,461 | 479 | 249 ms | 435 ms | 0 | 2 | 1682 ms | 184.9 MiB |
| 2 | 128 | land on 64 refs, each routed to its owner | 4,290 | 843 | 119 ms | 527 ms | 0 | 0 | 2422 ms | 276.4 MiB |
| 2 | 128 | reads, round robin: blob GET 15739/s, diff 15728/s, merge_base 15722/s | 237,710 | 47189 | 1.2 ms | 30.5 ms | n/a | n/a | 60.6 ms | 282.8 MiB |
| 2 | 1024 | land on main, routed to its owner | 3,381 | 573 | 1733 ms | 2709 ms | 0 | 20 | 1668 ms | 392.3 MiB |
| 2 | 1024 | land on 64 refs, each routed to its owner | 5,952 | 1095 | 845 ms | 1742 ms | 0 | 0 | 2367 ms | 447.7 MiB |
| 2 | 1024 | reads, round robin: blob GET 12756/s, diff 12743/s, merge_base 12654/s | 195,280 | 38153 | 5.5 ms | 417 ms | n/a | n/a | 71.8 ms | 464.6 MiB |
| 4 | 128 | land on main, routed to its owner | 4,227 | 827 | 152 ms | 184 ms | 0 | 2 | 1912 ms | 216.8 MiB |
| 4 | 128 | land on 64 refs, each routed to its owner | 4,609 | 906 | 108 ms | 458 ms | 0 | 0 | 3090 ms | 257.6 MiB |
| 4 | 128 | reads, round robin: blob GET 15996/s, diff 15984/s, merge_base 15977/s | 240,353 | 47956 | 1.5 ms | 25.3 ms | n/a | n/a | 64.4 ms | 261.4 MiB |
| 4 | 1024 | land on main, routed to its owner | 4,084 | 698 | 1387 ms | 1939 ms | 0 | 11 | 2997 ms | 366.5 MiB |
| 4 | 1024 | land on 64 refs, each routed to its owner | 7,014 | 1336 | 650 ms | 1724 ms | 0 | 0 | 2799 ms | 473.0 MiB |
| 4 | 1024 | reads, round robin: blob GET 13546/s, diff 13517/s, merge_base 13427/s | 204,701 | 40490 | 8.2 ms | 366 ms | n/a | n/a | 70.9 ms | 484.3 MiB |

100,000 files and 10,000 changesets of history on one log: store; every server is a separate nv-server serve process over the same directory, with durable writes. Each agent is a thread in the bench process with its own connections: it lands through the server that owns its ref (hash of the ref name modulo the server count) and reads through server agent mod N. Agents and servers share this machine's cores, so aggregate throughput is bounded by them, not by the servers.

Measured on commit a538c5a:

#### 12. Tier fan-out: 1 server ← 1 regional cache ← N node daemons

| daemons behind one cache | tier | requests (all rounds) | misses | hit rate (all rounds) | hit rate after the cold round | bytes from upstream | node sparse fetch p50 (warm rounds) |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 32 | daemon (one per node, 32) | 871,808 | 218,592 | 74.93% | 99.90% | 121.9 MiB | 415 ms |
| 32 | cache (regional, 1) | 218,592 | 6,831 | 96.88% | 96.88% | 3.8 MiB | 415 ms |
| 32 | authoritative server | 6,832 | n/a | n/a | n/a | n/a | 415 ms |
| 100 | daemon (one per node, 100) | 2,724,400 | 681,400 | 74.99% | 99.99% | 380.3 MiB | 1383 ms |
| 100 | cache (regional, 1) | 681,400 | 6,814 | 99.00% | 99.00% | 3.8 MiB | 1383 ms |
| 100 | authoritative server | 6,815 | n/a | n/a | n/a | n/a | 1383 ms |

Each node is a daemon process (nv-server daemon, 4 workers, on-disk cache) and one thread that fetches the sparse checkout of t00/ at the head of main through it: the trees from the root down, then every blob, in batched object requests. 4 rounds with 5 new lands on main before each. Coalesced in-flight requests count as hits. The cache misses once per new object and hits for every other node that asks for it, so its hit rate after the cold round is about 1 - 1/nodes; the server serves each object once per cache.
