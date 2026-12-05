# nanoversion

Version control for agent swarms, after Anthropic's Scion: the server commits, rebases, merges and lands; clients fetch only the trees and blobs they ask for; the repository lives in any object store (a directory, S3, Postgres, memory). Rust, std only, TigerStyle, tested by a deterministic simulator.

docs/DESIGN.md has the design and the numbers it is measured against. AGENTS.md has how to work here.

```
scripts/check
```
