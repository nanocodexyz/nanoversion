# nanoversion

Version control for agent swarms, after Anthropic's Scion: the server commits, rebases, merges and lands; clients fetch only the trees and blobs they ask for; the repository lives in any object store (a directory, S3, Postgres, memory). Rust, std only, TigerStyle, tested by a deterministic simulator.

docs/DESIGN.md has the design and the numbers it is measured against. AGENTS.md has how to work here. [site/](site/README.md) has the static documentation site and design system ([site/ds/](site/ds/index.html)).

```
scripts/check
```

## Measured

Scion is Anthropic's source control for agent swarms, and "The bar" in docs/DESIGN.md lists the numbers Anthropic reports for it. `bin/nanoversion-bench` measures each of those rows on nanoversion, and on git where git applies, with the same seeded workload for both: 100,000 files of about 2 KB, then 10,000 changesets (nanoversion's commits) on main of 1 to 5 files each, fed to nanoversion and to `git fast-import`. To land is to rebase a change onto main on the server and move main with one compare-and-swap; an agent is one thread or process doing that in a loop. Checkouts go through three tiers that answer the same object requests: the authoritative server, a regional cache, and a daemon on each node; a tier's cold round is its first, when it has nothing cached. Measured on commit cfc0e67 on one machine (4 cores of an AMD EPYC 9554, 14 GiB RAM, Linux 6.18), everything over loopback:

```
cargo build --release --workspace
sudo sysctl -w net.netfilter.nf_conntrack_max=262144
nice -n 19 target/release/nanoversion-bench --markdown --sizes 10000,100000,1000000
```

`--sizes` adds commit-cost rows at 10,000 and 1,000,000 files; `--help` lists the other knobs.

The sysctl matters on small VMs: with a conntrack table of 1,024 entries, loopback SYNs are dropped under connection churn, which stalls every client (nv, git and any HTTP server alike) by 1, 3 or 7 seconds. `nice` keeps the machine responsive during the 128-agent runs. The whole run takes about 7 minutes.

### Against Scion's bar

| Scion's bar | Scion | nanoversion here | git here, same workload |
| --- | --- | --- | --- |
| Changes merged per day | 30,000+ | 4,193 lands/s on one ref in-process (8 agents), 3,400/s over HTTP: 294 million a day extrapolated | 8 agents pushing to one branch land 0.5 changes/s; 3 of 80 changes gave up after 30 rejected pushes |
| Developer rebase | 2.7 s | 137 µs over HTTP for a 3-file change over 10,000 upstream changes, flat from 1 to 10,000 | `git rebase` 2.1 s in a full clone; `git merge-tree` + `commit-tree` 27.5 ms |
| Agent source control time per change | 3.7 min, from 34 min (9.2x) | 193 ms p50 (sync, edit, commit, land through the nv CLI) | 2,394 ms p50, 97.5 s p99 (pull --rebase, edit, commit, push with retries): 12x |
| CI checkout time | seconds, from minutes | CI diff of head against its merge base via API: 0.6 ms, 3.8 KiB; sparse checkout of 6,250 files: 197 ms warm | depth-2 partial clone + `git diff`: 647 ms, 2.8 MiB; partial sparse clone: 2.0 s |
| Cache hit rate per tier | over 99% | per-node daemon 99.97% after its cold round; regional cache 87.5% with 8 nodes behind it | no cache tier |
| Infrastructure CPU and memory | 200x less than git mirrors | agent loop: 1.75 s of server CPU per 1,000 changes, 145x less than git; full checkout: 4.9 s cold, 6x git's 0.8 s | 253 s per 1,000 agent changes; 0.8 s per full clone |
| Commit cost | scales with the change | 49.9 object reads from the store per change with 1,000 changesets of history, 57.1 with 100,000; 49.9 at 10,000 and at 1,000,000 files | git has no server-side commit to compare |

Not measured here: naive git traffic avoided and CI capacity freed, which need a fleet.

### Where git wins

- **Full checkout, bytes:** 128 MiB of compressed, deltified pack against 188 MiB of raw objects. nanoversion does not compress on the wire.
- **Full checkout, server CPU:** git upload-pack with a bitmap spends 0.8 s. Across the three tiers a full checkout costs 4.9 s cold and 1.0 s with a warm daemon. The authoritative server spends 0.24 s of that and the cache 1.15 s; the daemon spends 3.5 s, because it writes and reads one file per object.
- **Cold full checkout, wall time:** 7.0 s for git, 8.5 s for nanoversion (4.4 s once the node's daemon is warm).
- **Storage:** 128 MiB of git pack against 628 MiB of nanoversion objects, which are uncompressed and include derived trees, history trees and ancestry.
- **Regional cache hit rate:** below Scion's "over 99%" in this setup. The cache misses once per new object and hits once for every other node, so its hit rate is 1 - 1/nodes. It takes 100 nodes per cache to reach 99%.

### Bottlenecks seen

1. **Land contention on one ref.** A lost compare-and-swap repeats the whole server-side rebase. At 8 agents in-process there are 1.9 retries per land, and 6% of land attempts give up as `Refusal::Contended` after `land_attempts_max` (16) tries. Throughput peaks at 8 agents (4,193 lands/s) and falls to 2,228 lands/s at 128. In an A/B run at 128 agents over HTTP (`--sections lands --threads 128 --server-workers 64`, then `256`), 256 workers did worse than 64 (2,278 against 3,107 lands/s): more concurrent rebases means more lost races. Combining lands per ref inside the serving process would turn these retries into batches.
2. **The per-node daemon stores one file per object.** It spends 3.5 s of a cold full checkout's 4.9 s of tier CPU, and 1.0 s serving a warm one. A daemon that appends to segment files would put the tiers near the authoritative server's 0.24 s, below git's 0.8 s.
3. **MemoryStore was one mutex over a BTreeMap.** Fixed in 05b4699, which shards it into 64 `RwLock` hash maps. In an A/B run of the in-process sections just before and after it, land throughput went from 1,951 to 3,272 lands/s at 8 agents and from 1,515 to 3,200 at 32 (1.7x to 2.1x), and commit+land p50 at depth 10,000 went from 229 to 161 µs.

These are single-machine, single-ref, loopback numbers on a synthetic repository that is far smaller than Scion's (100 GB of history). They show how cost scales, not production capacity.

### Full tables

#### 1. Repository build

| system | store | files | changesets on main | build time | changesets/s | stored |
| --- | --- | --- | --- | --- | --- | --- |
| git fast-import + repack | bare repo, one pack + bitmap | 100,000 | 20,010 | 18.3 s + 6.1 s repack | 1091 | 128.2 MiB pack |
| nanoversion in-process | memory | 100,000 | 20,010 | 4.8 s | 4180 | 899,336 objects, 628.0 MiB |
| nanoversion over HTTP | nv-server serve --store memory | 100,000 | 20,010 | 6.4 s | 3117 | server RSS 739.2 MiB, server CPU 4880 ms |

Synthetic monorepo, seed 1: 100,000 files of about 2 KB of text in directories 4 to 6 deep, imported in changesets of 10,000 files, then 10,000 main-line changesets of 1 to 5 files, then 10,000 more for the rebase section.

#### 2. Land throughput: agents committing on a stale base and landing on main

| transport | agents | lands | lands/s | land p50 | land p99 | conflicts | contended | CAS retries | lands/day | vs Scion 30k/day | CPU per 1k lands | RSS |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| in-process memory | 1 | 17,401 | 3480 | 230 µs | 576 µs | 0 | 0 | 0 | 300,647,922 | 10022x | 287 ms | 1.2 GiB |
| in-process memory | 8 | 20,977 | 4193 | 387 µs | 17.5 ms | 1 | 1300 | 39,767 | 362,290,067 | 12076x | 941 ms | 2.6 GiB |
| in-process memory | 32 | 18,811 | 3756 | 393 µs | 66.5 ms | 5 | 1299 | 36,949 | 324,475,920 | 10816x | 1058 ms | 3.6 GiB |
| in-process memory | 128 | 11,239 | 2228 | 493 µs | 301 ms | 9 | 1419 | 29,768 | 192,466,678 | 6416x | 1754 ms | 4.7 GiB |
| HTTP, 64 workers | 1 | 11,608 | 2321 | 302 µs | 690 µs | 0 | 0 | 0 | 200,524,090 | 6684x | 364 ms | 1.1 GiB |
| HTTP, 64 workers | 8 | 17,016 | 3400 | 514 µs | 18.2 ms | 0 | 770 | 31,511 | 293,763,410 | 9792x | 1075 ms | 2.1 GiB |
| HTTP, 64 workers | 32 | 14,232 | 2834 | 2.4 ms | 52.4 ms | 5 | 602 | 37,323 | 244,894,313 | 8163x | 1268 ms | 3.3 GiB |
| HTTP, 64 workers | 128 | 11,360 | 2253 | 7.5 ms | 97.2 ms | 2 | 681 | 33,452 | 194,691,552 | 6490x | 1694 ms | 3.9 GiB |

Each agent loops for 5 s: read 1 to 3 random files at its previous base (always stale by at least its own last land), rewrite one line in each, then commit and land in one call; the server rebases onto main and compare-and-swaps. Lands/day extrapolates the measured rate over 86,400 s. CPU is the whole bench process in-process, and nv-server serve over HTTP.

#### 3. Rebase of one 3-file change over unrelated landed changes

| upstream changes | nanoversion in-process | nanoversion over HTTP | git rebase (full clone, worktree) | git merge-tree + commit-tree (no worktree) | Scion 2.7 s / nanoversion HTTP | git rebase / nanoversion HTTP |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 78 µs | 122 µs | 429 ms | 23.0 ms | 22221x | 3534x |
| 100 | 88 µs | 128 µs | 464 ms | 25.9 ms | 21074x | 3619x |
| 1,000 | 92 µs | 139 µs | 720 ms | 28.4 ms | 19380x | 5168x |
| 10,000 | 90 µs | 137 µs | 2085 ms | 27.5 ms | 19670x | 15188x |

Median of 5 runs each. nanoversion rebases on the server (Repo::rebase: three-way per changed path, then stores the new changeset and its derived trees); the client does not move. git rebase runs in a full clone with the change checked out, so it includes moving the worktree across the upstream changes; git merge-tree + commit-tree is git's closest worktree-free equivalent. Setting up the git clone took 6.1 s and is not counted.

#### 4. Commit cost against history depth and repository size

| files | history depth | build | commit+land p50 | p99 | store gets/change | puts/change | bytes read/change | bytes written/change |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 100,000 | 1,000 | 1.1 s | 113 µs | 185 µs | 49.9 | 36.9 | 24.9 KiB | 20.6 KiB |
| 100,000 | 10,000 | 2.5 s | 144 µs | 229 µs | 54.3 | 38.3 | 28.5 KiB | 21.6 KiB |
| 100,000 | 100,000 | 25.6 s | 210 µs | 345 µs | 57.1 | 38.1 | 31.5 KiB | 21.6 KiB |
| 10,000 | 1,000 | 0.2 s | 97 µs | 209 µs | 49.7 | 36.8 | 22.6 KiB | 18.4 KiB |
| 1,000,000 | 1,000 | 12.6 s | 234 µs | 435 µs | 49.9 | 36.9 | 39.0 KiB | 34.6 KiB |

200 commit+land operations of 1 to 5 edited files on the head of main per row, in-process over memory wrapped in a counting store. Gets and puts per change stay flat while history and size grow: cost follows the change, as Scion requires.

#### 5a. Checkout through server ← cache ← daemon (nanoversion) and git daemon (git)

| system | checkout | wall | files | objects to client | bytes to client | upstream traffic and CPU per tier | server-side CPU | client CPU | server peak RSS |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| nanoversion | sparse, cold tiers (t00/) | 381 ms | 6,250 | 6,810 | 11.7 MiB | cache→daemon 11.7 MiB, server→cache 11.7 MiB; CPU serve 20.0 ms, cache 60.0 ms, daemon 140 ms | 220 ms | 150 ms | 3.9 GiB |
| nanoversion | sparse, warm daemon (t00/) | 197 ms | 6,250 | 6,810 | 11.7 MiB | cache→daemon 0 B, server→cache 0 B; CPU serve 0 µs, cache 0 µs, daemon 60.0 ms | 60.0 ms | 130 ms | 3.9 GiB |
| nanoversion | full, cold tiers | 8462 ms | 100,000 | 109,119 | 187.9 MiB | cache→daemon 187.9 MiB, server→cache 187.9 MiB; CPU serve 240 ms, cache 1150 ms, daemon 3500 ms | 4890 ms | 3550 ms | 3.9 GiB |
| nanoversion | full, warm daemon | 4396 ms | 100,000 | 109,119 | 187.9 MiB | cache→daemon 0 B, server→cache 0 B; CPU serve 0 µs, cache 0 µs, daemon 1040 ms | 1040 ms | 3340 ms | 3.9 GiB |
| nanoversion | none: CI diff of head vs merge base via API | 642 µs | 2 | 3 | 3.8 KiB | merge base + diff API, blobs via daemon | 0 µs | 0 µs | 3.9 GiB |
| git | full (git clone) | 7011 ms | 100,000 | 509,884 | 128.2 MiB | none (no cache tier) | 800 ms | 8450 ms | 148.4 MiB |
| git | sparse (--filter=blob:none --sparse, t00/) | 2036 ms | 6,250 | 355,679 | 24.5 MiB | none (no cache tier) | 290 ms | 2510 ms | 149.7 MiB |
| git | none: --depth 2 --filter=blob:none --no-checkout + git diff HEAD~1 | 647 ms | 0 | 9,138 | 2.8 MiB | none (no cache tier) | 650 ms | 140 ms | 166.5 MiB |

Bytes to client: object payload the daemon served (nanoversion) or pack bytes received (git, which compresses and deltas). Server-side CPU: utime+stime of nv-server serve, cache and daemon, or of git daemon and the upload-pack and pack-objects it reaped, from /proc. Client CPU: the nv or git process and its children. Wall includes writing files.

#### 5b. Cache hit rate per tier

| tier | instances | hits (all rounds) | misses | hit rate (all rounds) | hit rate after the cold round |
| --- | --- | --- | --- | --- | --- |
| daemon (per node) | 8 | 599,104 | 54,656 | 91.64% | 99.97% |
| cache (regional) | 1 | 47,824 | 6,832 | 87.50% | 87.50% |

8 nodes each run a CI sparse checkout of t00/ at the head of main in each of 12 rounds, with 5 new lands before every round. Warm checkout p50 269 ms. Coalesced in-flight requests count as hits. A tier's hit rate after its cold round is 1 - new objects / requested objects, so it rises with the number of clients behind it.

#### 6. Agent source control time per change

| system | agents | changes | per change p50 | p99 | sync / pull | read+edit | commit | land / push | push retries | gave up | changes/s | server CPU per change |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| nanoversion (nv sync, edit, nv commit, nv land) | 8 | 80 | 193 ms | 294 ms | 53.1 ms | 427 µs | 68.6 ms | 73.9 ms | 0 | 0 | 38.7 | 1.8 ms |
| git (pull --rebase, edit, commit, push + retry) | 8 | 77 | 2394 ms | 97.5 s | 938 ms | 4.0 ms | 546 ms | 6001 ms | 209 | 3 | 0.5 | 253 ms |

git / nanoversion per change at p50: 12x; Scion reports 34 min → 3.7 min (9.2x). Setup, not counted per change: 8 nanoversion sparse clones in 1794 ms, 8 git full clones in 36.0 s. Each agent edits files in its own top-level directory, so neither system sees content conflicts; git agents retry pushes rejected as non-fast-forward.

#### 7. Server resources for the same work

| work | nanoversion server-side CPU | git server-side CPU | git / nanoversion | nanoversion server RSS | git server peak RSS |
| --- | --- | --- | --- | --- | --- |
| 1,000 lands over HTTP (8 agents) | 1075 ms | n/a (see agent loop) | n/a | 2.1 GiB | n/a |
| one full checkout (cold tiers) | 4890 ms | 800 ms | 0.2x | serve 3.9 GiB, cache 262.6 MiB, daemon 84.3 MiB | 148.4 MiB |
| one full checkout (warm daemon) | 1040 ms | 800 ms | 0.8x | serve 3.9 GiB, cache 262.6 MiB, daemon 84.3 MiB | 148.4 MiB |
| one sparse checkout (warm daemon) | 60.0 ms | 290 ms | 4.8x | serve 3.9 GiB, cache 262.6 MiB, daemon 84.3 MiB | 149.7 MiB |
| one CI diff without a checkout | 0 µs | 650 ms | n/a | serve 3.9 GiB, cache 262.6 MiB, daemon 84.3 MiB | 166.5 MiB |
| 1,000 agent changes (8 agents, full loop) | 1750 ms | 253.4 s | 145x | serve 4.0 GiB | see checkout rows |

git server peak RSS is sampled every 5 ms over git daemon's children. nanoversion's serve RSS includes the whole repository when the server runs over the memory store; over dir:, S3 or Postgres it holds none of it.
