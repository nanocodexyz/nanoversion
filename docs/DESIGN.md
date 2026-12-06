# Design

nanoversion takes the design Anthropic described in [Redesigning source control at Anthropic](https://www.anthropic.com/engineering/redesigning-source-control) (Scion, Oct 2026), which builds on Meta's Mononoke and its Bonsai data model, and makes it small, dependency-free and hostable on any object store.

## The bar

What Anthropic reports for Scion, which nanoversion measures itself against with `bin/nanoversion-bench`:

| Metric | Scion |
| --- | --- |
| Changes merged per day | 30,000+ (Sep 2026), from 2,500 (May 2026) |
| Checkouts per day for CI | ~25 million |
| Naive git traffic avoided | 600+ PB/day (100 GB main history, 25 GB compressed working copy) |
| Infrastructure CPU and memory | 200x less than the git mirror fleet |
| CI checkout time | seconds, from minutes (two orders of magnitude) |
| CI CPU capacity freed | 25% |
| Cache hit rate per tier | over 99% |
| Developer rebase | 2.7 s, from 13 s (4.8x) |
| Agent source control time per change | 3.7 min, from 34 min (9.2x) |
| Commit cost | scales with the change, not the repository |

## Principles

- Clients are always online. The server is reachable; clients fetch what they need when they need it.
- Client-server asymmetry. The server answers history and blame, creates commits, merges and rebases. The client keeps a bounded object cache, lays out a working copy and computes almost nothing.
- Every query the client uses is an API, so jobs (CI, bisect, revert, deploy) need no local repository.
- Everything scales horizontally. No packfiles, no repository maintenance, no fully materialized copy anywhere.
- Commits are cheap, incremental and lock-free. Refs are discouraged except main and release or deploy refs; moving one is a single compare-and-swap, separate from creating changesets.
- The working copy is optional and sparse by design.

## Data model

A **changeset** is the unit of work: parents (0 to 2, first parent is the main line), author, message, time, and the sorted list of files that changed relative to the first parent, each a `Put` (path, kind, content hash, size) or a `Delete`. Its id is the BLAKE3 hash of its canonical encoding (`Changeset::encode`). File contents are blobs keyed by the BLAKE3 hash of their bytes. The id scheme is named by `Hash::SCHEME` (`blake3`): every request `nv` sends and every answer `nv-server` gives carries it in the `x-nv-id` header, and either side refuses the other's scheme when it differs, so a future change of hash is a new scheme name rather than silently mismatched ids.

The object store holds immutable objects in namespaces (`Namespace`): `Blob`, `Changeset`, `Tree`, and `Derived(kind)`. Refs are the only mutable state, and only through `RefStore::compare_and_swap`.

## Derived data

Everything that is not the changeset itself is derived data, defined recursively: its value for a changeset is computed from that changeset and its parents' values, lazily on first request, and stored under `Derived(kind)` keyed by the changeset id (or a hash of changeset id and path). Because inputs are immutable, any server computes the same bytes, and any cache can hold them forever. Kinds:

- **Root tree** (`Repo::root_tree`): a content Merkle tree of directories (`Tree`, in `Namespace::Tree`, keyed by the hash of its encoding) built from the first parent's root tree by rewriting only the directories on changed paths. Two changesets with the same content share trees, so checkouts dedupe across commits.
- **History tree**: the same shape, but each entry holds the id of the changeset that last changed that path. `Repo::history` walks it: last change of a path, then the same lookup in that changeset's first parent, and so on. `Repo::blame` is computed only at changesets that changed the file, from the blame at the previous change plus a line diff.
- **Generation and skip list**: generation is one more than the largest parent generation; the skip list holds first-parent ancestors at power-of-two distances, so ancestry and merge base cost O(log n).

## Server-side operations

All on `Repo<S: ObjectStore + RefStore>`:

- `commit`: validate (limits, paths, blobs exist, parents exist), store, return the id. Cost O(changes).
- `diff(from, to)`: compare root trees, skipping equal subtree hashes. Cost O(difference).
- `rebase(changeset, onto)`: for each changed path compare the base (first parent), ours and onto. Untouched upstream, take ours; identical, take it; both edited text, three-way line merge; anything else is a `Conflict` naming the paths. Cost O(changes x depth), never O(history).
- `land(ref, changeset)`: read the ref, rebase onto it when it moved, compare-and-swap; retry up to `land_attempts_max`, then `Refusal::Contended`. No global lock and no merge queue: concurrent lands that touch different files never conflict, and ones that touch the same lines get a typed conflict an agent can fix.
- `merge`, `merge_base`, `is_ancestor`, `lookup`, `read_file`, `history`, `blame`.

## Land combining

Lands to one hot ref by many agents at once would each rebase, lose the compare-and-swap to whoever moved the ref first, and rebase again. Instead each authoritative server combines them, and the ref still moves only by compare-and-swap, so any number of servers stay correct over one store without agreeing on anything else.

- `Repo::land_prepare(ref, changeset)` runs in the caller's thread: it reads the head and resolves the candidate against it (the three-way work of `rebase`, without storing anything). A conflict, an already-present change or a candidate that is already the head finishes here. Merge changesets land through `land` directly.
- `nanoversion_protocol::Combiner` gives each ref one lane: a thread that owns the ref's land log and a mailbox bounded by `mailbox_lands_max` (full is `Refusal::Full`), with at most `lanes_max` lanes. `RepoService` lands through it when `nv-server serve` runs with `--land-combiner on` (the default).
- The lane drains up to `land_batch_max` prepared candidates into `Repo::land_round`, which reads the head once and stacks candidates on it, one new changeset each with the previous one as parent. A candidate prepared against an older head is reused as is when no path changed since then overlaps a path the candidate proposes (the same file, a directory it puts under, or a file over one of its directories), and resolved again against the head otherwise. Overlap is checked against every proposed path, not only the ones its resolution kept: a change already present at the older head may need a three-way merge at the newer one. The `LandLog` keeps the paths changed by each head the lane has seen, up to `land_log_heads_max`; a head moved by another server is read back along first parents up to `land_walk_changesets_max`, and past that every candidate is resolved again.
- Candidates stacked in one round propose paths disjoint from what the candidates before them changed, so each one's resolved changes are also its changes on top of them. One that overlaps a candidate already stacked waits for the next round; one that conflicts is refused alone.
- The top of the stack gets its root tree from one rewrite of the head's root tree with the union of the stack's changes. The round returns a `HistoryJob` (head, top, and each change with the changeset that made it), and `Repo::derive_history` rewrites the head's history tree the same way; the lane hands jobs to a history thread of its own through a channel bounded by `history_jobs_max`, so history trees are built off the lane, in order. Both trees are canonical, so they are the same bytes a changeset-by-changeset rewrite gives, which the simulator checks against a from-scratch rebuild. Trees of the changesets inside the stack, and a history tree whose job has not run yet, are derived lazily when someone asks. If the root rewrite is refused (a directory past `tree_entries_max`, or a candidate whose shape is invalid), the round stores the stack one changeset at a time and refuses only the candidate at fault.
- `POST /v1/write` with a ref to land, through the combiner, commits with `Repo::commit_for_land`: the same checks as `commit` (limits, parents exist, blobs exist with the stated size, without hashing them again), but it stores only the changeset; its trees and ancestry are derived when the round or a query needs them. The candidate's own trees would be thrown away when it is rebased, and the round's root rewrite validates its shape before the ref moves.
- Each lane keeps a cache of decoded trees (`TreeCache`, two generations of `land_tree_cache_entries_max / 2` entries each) that the round reads and writes through, so the directories near the root that every round rewrites are decoded once, not once per round.
- One compare-and-swap moves the ref from the head to the top. Each caller gets its own landed changeset and the one before it on the ref. A lost compare-and-swap keeps the stack's resolved changes for the next round, checked against the paths the new head changed; an outcome-unknown one is resolved by ancestry, as in `land`. A candidate that loses `land_attempts_max` rounds is `Refusal::Contended`.
- A round reads and writes through an overlay backed by the lane's cache of objects it has read or written (two generations of `land_overlay_objects_max / 2`, trees aside), so the ancestry and derived hashes of the heads it stacks on are read, and decoded by a framed store, once per lane rather than once per round. Stacked changesets get their ancestry from the lane's map of decoded ancestry records (cleared past `land_overlay_objects_max` entries), since consecutive changesets share most skip-list targets.

## Object frames and compression

An object is addressed by the BLAKE3 hash of its uncompressed bytes. What a store holds, and what a server sends, is a frame of those bytes (`core::frame`): a magic byte, flags, the raw length as a varint, an optional 8-byte dictionary id, an optional delta base (key and depth), then a stream. The codec is written here: LZ77 over hash chains (`core::lz`: matches of 4 to 65,539 bytes, distances up to 1 MiB, `chain_steps` candidates per position, and a step that grows after runs of misses) and canonical Huffman codes limited to 12 bits (`core::huffman`). A stream is blocks of up to 128 KiB, each stored, coded with its own tables, or coded with one of the dictionary's prebuilt table sets; the encoder takes the cheapest, and an object the codec cannot shrink is framed raw. A decoder refuses a frame whose raw length passes the caller's bound before it allocates anything, never writes past the raw length, and requires the stream to end exactly there, so a hostile frame cannot expand.

- **Dictionary.** `FramedStore` samples the objects it stores, up to a third of `train_sample_bytes` each of blobs, trees and the rest, and trains as soon as the blob and tree samples are full a dictionary (`core::dictionary`): up to 64 KiB of content, picked greedily as the 64-byte segments that cover the most 8-byte grams shared across samples, plus two Huffman table sets (text and structured objects) counted from compressing the samples against that content. A dictionary is an immutable object under `Derived(200)`, keyed by the first 8 bytes of its hash, and its hash is pinned in the ref `nv/dictionary` by compare-and-swap, so every server over the store adopts the first one trained. Small objects (2 KB files, trees) compress against the dictionary's content and tables instead of paying for their own.
- **Deltas.** A tree rewritten from a base tree is put with `ObjectStore::put_delta`; `FramedStore` stores it as a stream whose history starts with the base's bytes, which usually costs the changed entries and little else. Depth is the base's depth plus one, bounded by `delta_depth_max` (a deeper one is stored whole); a bounded decoded cache keeps recent trees, so reading a chain rarely touches the store more than once. A delta is never sent: `get_frame` rebuilds a self-contained frame for it.
- **Determinism.** The same object can be framed differently by two servers (before and after the dictionary is trained, or against different bases). The backends refuse a put of different stored bytes as `StoreError::Corrupt`; `FramedStore` then decodes the stored frame and accepts it if the bytes are equal, and panics if an addressed object is rewritten with different bytes.
- **Cost.** Derived records (hashes, ancestry) and objects under `compress_bytes_min` (128 bytes) are framed raw without trying the codec. Compression runs on put and decoding on get, both bounded by the object's size, so the cost of commit and land still follows the change. `nv-server serve --compress off` stores raw frames.

The simulator runs every seed over a `FramedStore` with random chain steps, depth bound, cache size, training threshold and dictionary size, and its Frame invariant checks each new object: delta depth within the bound, a round trip of a fresh encoding with and without the dictionary, refusal one byte under the raw length, a mutated frame that never decodes past its bound, and segment records (below) that come back intact or not at all after a torn tail or a flipped bit.

## Fetch protocol and tiers

Clients never say what they have. They ask for objects they want, by hash: starting from a root tree, fetch the trees missing from the local cache, recursively, only under the directories requested (sparse), then the blobs (or fetch blobs on first read: virtual). Every request is for an immutable object, so any tier can answer it.

`nv-server` (authoritative, over a store), `nv-server cache` (regional, bounded in-memory, forwards misses upstream) and `nv-server daemon` (per node, bounded on-disk) answer the identical object RPC, so a client never knows the topology. Mutations and queries go to an authoritative server; any number of them can run over one store because all writes are immutable puts or a ref CAS.

- `POST /v1/frames` takes a list of wants (namespace, hash) and answers each with its self-contained frame; `GET /v1/frame/{namespace}/{hash}` answers one, cacheable as immutable. `/v1/objects` and `/v1/object` answer raw bytes for callers that want them.
- The authoritative server sends the frames its store holds without recompressing. Tiers cache and send frames as opaque bytes; with `--verify on` (the default) a tier decodes and hash-checks a frame once, when a miss brings it in.
- `RemoteRepo` decodes and verifies every frame it receives. A frame names its dictionary by id; the client fetches the dictionary once as the want `(Derived(200), id)` and checks that its hash matches the id.
- The node daemon stores frames in append-only segment files (`DIR/NNNN.seg`, rolled at `--segment-bytes-max`). A record is magic, length, namespace, key, the frame and a CRC-32 (`core::segment`). An in-memory index maps each key to its segment, offset and length, so a hit is one `pread`. Eviction drops whole segments, least recently read first. On start the daemon scans every segment, rebuilds the index and truncates a torn tail at the first record whose checksum fails.

## Horizontal scale

An authoritative server keeps no state of its own: every object is an immutable put and every mutation ends in a ref compare-and-swap, so any number of `nv-server serve` processes run over one store (`log:` on a shared disk, S3 or Postgres, or `shards:` of them). They need no coordination: a server that misses an object another one wrote finds it on its next refresh of the store, and two servers landing on one ref race only on its compare-and-swap. A client spreads reads over the servers and sends every land for a ref to the server that owns it (the hash of the ref name modulo the server count), so one ref's lands meet in one process and never race a compare-and-swap across processes; different refs land on different servers in parallel. The memory a serve process holds is its store's index (`log_index_entries_max` 16-byte slots, refused as full past the bound), the framed store's bounded decoded cache, and the requests in flight on its workers; over `memory` it also holds the whole repository, which is why that store is for tests.

`nanoversion-bench` measures this: `--sections scale` streams a repository of tens of millions of objects through `Repo::commit` and times queries across its whole history, `--sections fleet` runs N serve processes over one log store under hundreds of agents, and `--sections fanout` puts one regional cache in front of up to a hundred node daemons.

## Stores

`nanoversion_stores::open(url, credentials, config)` picks a backend from a URL: `memory`, `dir:/path`, `log:/path`, `shards:URL|URL|...`, `s3://KEY:SECRET@host:port/bucket?region=R&prefix=P`, `postgres://user:pass@host:port/db` or `postgres:///db?host=/var/run/postgresql`. Credentials passed explicitly override the URL's, and no error or `Debug` output carries a secret. A put whose key already holds different bytes is `StoreError::Corrupt`, because the backend is outside input.

- `MemoryStore` (core): for the simulator and tests.
- Log: append-only segments for repositories of tens of millions of objects, where a file per object costs a millisecond of fsyncs and a 4 KiB block. Each process appends to its own segment files `ROOT/segments/{instance}-{sequence}.log`; a record is namespace, key, length, bytes and a 64-bit checksum. An in-memory open-addressing index maps an 8-byte tag of namespace and key to segment, offset and length in 16 bytes per slot, bounded by `log_index_entries_max`; a get reads the record with one `pread` and compares the full key. A segment rolls at `log_segment_bytes_max` and is sealed with an index file `{name}.index` listing its entries, so opening a store loads index files and scans only unsealed tails. A get that misses re-reads the segment directory and the unsealed tails other processes are appending to, so any number of processes serve one store: an object a peer wrote before moving a ref is found by the next reader that misses it. Refs are 40-byte files (hash and checksum) under `ROOT/refs/`, read without a lock (a torn read fails its checksum and is retried) and moved under an exclusive `flock`. With `sync_writes` a compare-and-swap first fsyncs this process's segment (concurrent callers share one fsync), then compares and writes the ref under the lock, releases it and fsyncs the ref before reporting success, so a durable ref never names an object that is not. A changeset committed through one process and landed through another is durable once the first process's next compare-and-swap or seal syncs it.
- Every simulator seed also drives three handles (three servers) over one two-shard log store in a temporary directory with 4 KiB segments: random puts, repeated and conflicting puts, gets from other handles, compare-and-swap with fresh and stale expectations, ref listing and reopening a handle, all checked against a model. Store canaries (`StoreCanary`: a get that skips the peer refresh, a seal that drops an entry, a compare-and-swap that ignores its expectation, a shard router that disagrees with itself) show each check catches its bug.
- Sharded: `shards:URL|URL|...` spreads objects over up to `SHARDS_MAX` backends by the first two bytes of the key (contiguous prefix ranges, so a shard splits in two by halving its range) and keeps refs on the first. Each shard keeps its own writer and index, so puts and gets on different shards never share a lock.
- Directory: objects at `ROOT/{namespace}/{hex[0..2]}/{hex}`, written to a temp file, fsynced and hard-linked into place so a put never overwrites. Refs at `ROOT/refs/{escaped name}`; CAS holds an `O_EXCL` lock file, reads, writes a temp file and renames it over the ref. A lock held past `ref_lock_wait_ms` (a crashed writer) is `StoreError::Timeout`, never broken silently.
- S3-compatible: path-style requests signed with SigV4. Objects at `{prefix}/{namespace}/{hex}` put with `If-None-Match: *`; refs at `{prefix}/refs/{name}` as 32 raw bytes, created with `If-None-Match: *` and moved with `If-Match` on the ETag of the version read; 412 or 409 is a lost CAS. `list_refs` pages ListObjectsV2. Plain HTTP only (std has no TLS): put TLS in a sidecar or use a private network.
- Postgres: `nv_object(namespace, key, bytes)` and `nv_ref(name, hash)`, created on open. Put is `INSERT ... ON CONFLICT DO NOTHING`; CAS is a conditional `UPDATE` (or that insert when the ref is new), won when CommandComplete reports one row. Wire protocol v3 with trust, cleartext or SCRAM-SHA-256 auth (md5 is refused), binary bytea parameters and a pool bounded by `pool_connections_max`. Plain TCP or a Unix socket, no TLS.

## At the edge: Cloudflare Workers

The authoritative server also runs on Cloudflare Workers, speaking the same HTTP protocol, so `nv` clones, commits and lands against a Worker URL unchanged. `crates/core` builds for `wasm32-unknown-unknown` as is: it reads no clock, thread, disk or network, and its BLAKE3 picks its SIMD path per target: AVX-512, AVX2 or SSE4.1 detected at run time on x86_64, NEON on aarch64, and simd128 on wasm32 (enabled for every wasm build in `.cargo/config.toml`), with a portable path for one chunk and anything else.

**The step machine** (`crates/wasm`, package `nanoversion-wasm`). A Worker is async and a wasm call is sync, so a request runs as a step over an `Overlay` store. A read the host already holds answers at once; a read it lacks is recorded and fails the step, which returns `Need [(namespace, hash)]` instead of an answer. The host fetches those from R2 in parallel and calls again with the next round number. Every step is deterministic over immutable objects, so a replay reaches the same point and goes further; nothing a step computed after a miss is ever answered (the `Edge` invariant, canary `step-answers-on-miss`). Ref swaps are staged inside the step and handed to the host only with its answer. Round 0 asks for the request's known inputs together (a land's changeset, a commit's parents and blobs). Derived data keyed by a changeset that exists only as this context's unflushed put (root tree, history tree, ancestry) cannot be in the store yet, so it is absent without a round; if the changeset was in fact stored before, recomputing gives the same bytes. Bounds: `StepConfig::needs_max` objects per round and `rounds_max` rounds per request, each a `Refusal::Full`. The ABI has no bindings crate: exports `nv_alloc`, `nv_free`, `nv_step` and `nv_unavailable` over length-prefixed frames; imports `object_get`, `object_put`, `object_fresh`, `ref_get`, `ref_cas` and `ref_list` from module `nv` (workers/README.md has the frames).

**Storage.** Objects live in an R2 bucket at `{repo}/{namespace}/{hex}`, the S3 store's layout with the repository as prefix. Refs live in a Durable Object per repository (`RepoObject`, `idFromName(repo)`), in its storage at `ref/{name}` and in memory.

**The Durable Object is the land combiner.** It queues land, ref compare-and-swap and write calls and takes up to `BATCH_CALLS_MAX` (128) at a time into one step on `/v1/edge/round`, which only the Durable Object can reach. Round 0 asks for every call's inputs at once. The step answers the calls that are not lands, commits each write's changeset, then lands every candidate per ref through core's combiner: `Repo::land_prepare` resolves each against the head and `Repo::land_round` stacks them on it with one rewrite of the top's trees and one ref move. Every staged swap wins, so a land is never `Contended`. Then the Durable Object writes the batch's new objects to R2, moves the refs in one storage put and answers every call. Objects reach R2 before any ref names them; a failed write answers the whole batch with a store refusal and moves no ref. A round step has its own bound, `round_rounds_max`, because a batch's misses arrive one level of history at a time. The object's bounded cache (`REPO_CACHE_BYTES_MAX`) keeps objects up to 1 KiB (changesets, derived pointers, ancestry, small trees) in their own pool with three quarters of the budget, so the skip-list reads of each new changeset are not evicted by large trees.

**Everything else is stateless.** Commit, rebase, merge, diff, history, blame and file reads run in whichever Worker isolate takes the request, over the isolate's bounded cache (`CACHE_BYTES_MAX`), and their writes reach R2 before the answer. `GET /v1/object/...` and `GET /v1/frame/...` answer from Cloudflare's cache (Cache API), then the isolate, then R2, with `cache-control: public, max-age=31536000, immutable`: the CDN is the cache tier, in every Cloudflare location. R2 holds raw objects, so frames on the wire (`/v1/frames`, `/v1/frame`) are raw frames: the Worker does not compress yet. Repositories are addressed by path: `/v1/...` is `default` and `/{repo}/v1/...` any other, which works with `nv clone http://host/{repo}` because the client keeps a base path.

Measured with `workers/bench/lands.ts` (`npm run bench -- AGENTS LANDS`), which drives the same `Combiner` and wasm under node with an in-memory bucket, so it is the Durable Object's compute and nothing else. Each agent writes a 2-file change on its last landed head, so every land after the first is rebased:

| agents | lands | lands/s | per land | calls per batch | store rounds per batch | refused | objects put per land |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 2,000 | 3,108 | 322 µs | 1 | 0 | 0 | 16 |
| 128 | 20,480 | 594 | 1.7 ms | 128 | 2.0 | 0 | 28.9 |

With rebases each land writes its own changeset and the rebased one with their trees (about 19 trees, 38 KiB), and SHA-256 of those trees is a third of the time: wasm has no SHA instructions, where the native server uses x86 SHA extensions. One Durable Object is one thread, so this is the ceiling for one ref at the edge; repositories run in parallel objects.

`scripts/e2e-workers.sh` runs `nv` against `wrangler dev` (workerd with local R2 and Durable Object emulation): clone, concurrent lands rebased in the Durable Object, a same-line conflict, history and blame, a sparse clone and concurrent agents landing through `nv write`. `workers/` deploys with `npx wrangler deploy` once the bucket exists. `nv` speaks plain HTTP only, so a deployed Worker needs a route that does not force HTTPS or a TLS-terminating proxy beside the client.

## Toward production

The end state is changesets as the unit that ships: a deploy ref (`deploy/<env>`) is moved by compare-and-swap from a metric, an approval or a nanofactory rollout, and `diff(deployed, candidate)` is the versioned change that goes out. Nanocode cloud agents commit and land through the API without a checkout.
