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

A **changeset** is the unit of work: parents (0 to 2, first parent is the main line), author, message, time, and the sorted list of files that changed relative to the first parent, each a `Put` (path, kind, content hash, size) or a `Delete`. Its id is the SHA-256 of its canonical encoding (`Changeset::encode`). File contents are blobs keyed by the SHA-256 of their bytes.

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
- The top of the stack gets its root and history trees from one rewrite of the head's trees with the union of the stack's changes, each history entry naming the changeset that made it; both trees are canonical, so they are the same bytes a changeset-by-changeset rewrite gives, which the simulator checks against a from-scratch rebuild. Trees of the changesets inside the stack are derived lazily when someone asks. If that rewrite is refused (a directory past `tree_entries_max`), the round stores the stack one changeset at a time and refuses only the candidate at fault.
- One compare-and-swap moves the ref from the head to the top. Each caller gets its own landed changeset and the one before it on the ref. A lost compare-and-swap keeps the stack's resolved changes for the next round, checked against the paths the new head changed; an outcome-unknown one is resolved by ancestry, as in `land`. A candidate that loses `land_attempts_max` rounds is `Refusal::Contended`.
- A round reads and writes through an overlay of the objects it touched, up to `land_overlay_objects_max`, so the trees and ancestry of the head it stacks on are read once.

## Fetch protocol and tiers

Clients never say what they have. They ask for objects they want, by hash: starting from a root tree, fetch the trees missing from the local cache, recursively, only under the directories requested (sparse), then the blobs (or fetch blobs on first read: virtual). Every request is for an immutable object, so any tier can answer it.

`nv-server` (authoritative, over a store), `nv-server cache` (regional, bounded in-memory, forwards misses upstream) and `nv-server daemon` (per node, bounded on-disk) answer the identical object RPC, so a client never knows the topology. Mutations and queries go to an authoritative server; any number of them can run over one store because all writes are immutable puts or a ref CAS.

## Horizontal scale

An authoritative server keeps no state of its own: every object is an immutable put and every mutation ends in a ref compare-and-swap, so any number of `nv-server serve` processes run over one store (`log:` on a shared disk, S3 or Postgres, or `shards:` of them). They need no coordination: a server that misses an object another one wrote finds it on its next refresh of the store, and two servers landing on one ref race only on its compare-and-swap. A client spreads reads over the servers and sends every land for a ref to the server that owns it (the hash of the ref name modulo the server count), so one ref's lands meet in one process and never race a compare-and-swap across processes; different refs land on different servers in parallel. The memory a serve process holds is its store's index (`log_index_entries_max` 16-byte slots, refused as full past the bound), the framed store's bounded decoded cache, and the requests in flight on its workers; over `memory` it also holds the whole repository, which is why that store is for tests.

`nanoversion-bench` measures this: `--sections scale` streams a repository of tens of millions of objects through `Repo::commit` and times queries across its whole history, `--sections fleet` runs N serve processes over one log store under hundreds of agents, and `--sections fanout` puts one regional cache in front of up to a hundred node daemons.

## Stores

`nanoversion_stores::open(url, credentials, config)` picks a backend from a URL: `memory`, `dir:/path`, `log:/path`, `shards:URL|URL|...`, `s3://KEY:SECRET@host:port/bucket?region=R&prefix=P`, `postgres://user:pass@host:port/db` or `postgres:///db?host=/var/run/postgresql`. Credentials passed explicitly override the URL's, and no error or `Debug` output carries a secret. A put whose key already holds different bytes is `StoreError::Corrupt`, because the backend is outside input.

- `MemoryStore` (core): for the simulator and tests.
- Log: append-only segments for repositories of tens of millions of objects, where a file per object costs a millisecond of fsyncs and a 4 KiB block. Each process appends to its own segment files `ROOT/segments/{instance}-{sequence}.log`; a record is namespace, key, length, bytes and a 64-bit checksum. An in-memory open-addressing index maps an 8-byte tag of namespace and key to segment, offset and length in 16 bytes per slot, bounded by `log_index_entries_max`; a get reads the record with one `pread` and compares the full key. A segment rolls at `log_segment_bytes_max` and is sealed with an index file `{name}.index` listing its entries, so opening a store loads index files and scans only unsealed tails. A get that misses re-reads the segment directory and the unsealed tails other processes are appending to, so any number of processes serve one store: an object a peer wrote before moving a ref is found by the next reader that misses it. Refs are 40-byte files (hash and checksum) under `ROOT/refs/`, read under a shared `flock` and moved under an exclusive one; with `sync_writes` a compare-and-swap first fsyncs this process's segment, then the ref, so a durable ref never names an object that is not. A changeset committed through one process and landed through another is durable once the first process's next compare-and-swap or seal syncs it.
- Every simulator seed also drives three handles (three servers) over one two-shard log store in a temporary directory with 4 KiB segments: random puts, repeated and conflicting puts, gets from other handles, compare-and-swap with fresh and stale expectations, ref listing and reopening a handle, all checked against a model. Store canaries (`StoreCanary`: a get that skips the peer refresh, a seal that drops an entry, a compare-and-swap that ignores its expectation, a shard router that disagrees with itself) show each check catches its bug.
- Sharded: `shards:URL|URL|...` spreads objects over up to `SHARDS_MAX` backends by the first two bytes of the key (contiguous prefix ranges, so a shard splits in two by halving its range) and keeps refs on the first. Each shard keeps its own writer and index, so puts and gets on different shards never share a lock.
- Directory: objects at `ROOT/{namespace}/{hex[0..2]}/{hex}`, written to a temp file, fsynced and hard-linked into place so a put never overwrites. Refs at `ROOT/refs/{escaped name}`; CAS holds an `O_EXCL` lock file, reads, writes a temp file and renames it over the ref. A lock held past `ref_lock_wait_ms` (a crashed writer) is `StoreError::Timeout`, never broken silently.
- S3-compatible: path-style requests signed with SigV4. Objects at `{prefix}/{namespace}/{hex}` put with `If-None-Match: *`; refs at `{prefix}/refs/{name}` as 32 raw bytes, created with `If-None-Match: *` and moved with `If-Match` on the ETag of the version read; 412 or 409 is a lost CAS. `list_refs` pages ListObjectsV2. Plain HTTP only (std has no TLS): put TLS in a sidecar or use a private network.
- Postgres: `nv_object(namespace, key, bytes)` and `nv_ref(name, hash)`, created on open. Put is `INSERT ... ON CONFLICT DO NOTHING`; CAS is a conditional `UPDATE` (or that insert when the ref is new), won when CommandComplete reports one row. Wire protocol v3 with trust, cleartext or SCRAM-SHA-256 auth (md5 is refused), binary bytea parameters and a pool bounded by `pool_connections_max`. Plain TCP or a Unix socket, no TLS.

## Toward production

The end state is changesets as the unit that ships: a deploy ref (`deploy/<env>`) is moved by compare-and-swap from a metric, an approval or a nanofactory rollout, and `diff(deployed, candidate)` is the versioned change that goes out. Nanocode cloud agents commit and land through the API without a checkout.
