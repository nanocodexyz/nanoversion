# nanoversion

Version control for agent swarms: every commit, rebase, merge and land happens on the server, clients fetch only the objects they ask for, and the whole repository lives in any object store (memory, a directory, S3, Postgres). docs/DESIGN.md is the system. This file is how to work here.

## Code

- Rust, std only. No dependencies outside this workspace: we write our own SHA-256, HTTP/1.1, S3 SigV4 and Postgres wire protocol. A dependency needs its cost in the commit message and why std does not do.
- Follow TigerStyle as nanocode applies it (https://github.com/nanocodexyz/nanocode/blob/master/TIGER_STYLE.md): assert our invariants, return typed errors for outside input, name every bound with its unit last, iterate deterministically (BTreeMap, sorted Vec) wherever order reaches bytes, the wire or a decision.
- `crates/core` reads no clock, randomness, environment, network or disk. Time arrives in the changeset, storage only through `ObjectStore` and `RefStore`.
- Every object is immutable and content-addressed or keyed by a deterministic function of immutable inputs. A put of different bytes under an existing key is a panic.
- Every limit lives in `Config` (caller policy) or is a protocol constant. Reaching one is `Refusal::Full` naming the bound, never a silent drop or truncation.
- The cost of commit, rebase and land scales with the size of the change, never with the size of the repository or its history.
- No code comments, doc comments or unit tests. The simulator is the test suite.
- JavaScript and TypeScript use Bun only (`bun install`, `bun run`, `bunx`, `bun <script>`). Never use `npm`, `npx`, or `node`.

## Simulator

- `bin/nanoversion-sim` is deterministic: every run is a seed, and a failure replays with `--seed N`.
- A new invariant comes with a `Canary` in `crates/core` (a planted bug placed where the code it guards lives) that `--canaries` shows the invariant catches.

## Checks

- `scripts/check` is the gate: fmt, clippy with warnings denied, a release build, a sim sweep and every canary.
- Back performance claims with `bin/nanoversion-bench` numbers measured on the current head, and put them in the commit message.

## Git and swarms

- Master only. Push each change straight to master in small commits that keep `scripts/check` passing: no pull requests and no other branches.
- Many agents push at once. Take a write scope no other agent holds, rebase on origin/master before every push, and never force-push or rewrite someone else's commit.
- Commit messages are `type(scope): summary`, then why, with the commands and measurements behind it. This repository is public: no internal links or private details.
- End every session with `git status` clean and nothing ahead of origin/master.
