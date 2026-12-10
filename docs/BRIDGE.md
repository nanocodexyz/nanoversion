# Nanoversion <-> GitHub Bridge SDK

`@nanoversion/bridge` is a zero-runtime-dependency TypeScript/Bun SDK and GitHub Composite Action for synchronizing a GitHub repository with a Nanoversion repository directly from your own GitHub Actions workflows.

## Why a CI-side SDK instead of a central push bot

Rather than granting a central service write access to your GitHub repositories:

- **Your credentials stay in your repo:** workflows run with GitHub's short-lived `GITHUB_TOKEN` scoped to the repository.
- **Branch protection & PR gates remain yours:** export Nanoversion lands directly into `main` via fast-forward merge commits, or route them into review branches (`nv/<branch>`) and open Pull Requests.
- **Full customization:** sync single branches or glob patterns (`main,agent/*`), filter paths (e.g. skip secrets or generated directories), rewrite commit messages, choose commit-by-commit vs. snapshot imports, or compose custom workflows with the typed `NanoversionClient`.
- **Works everywhere:** speaks Nanoversion's binary `/v1/...` HTTP protocol directly—identical behavior against `https://nanoversion.nanocode.xyz/<repo>` and any self-hosted `nv-server` (with optional bearer `token`).

## Architecture

```text
GitHub Actions Runner (ephemeral)
  ├── GitRepo (pure git plumbing: rev-parse, diff-tree, cat-file, hash-object, mktree, commit-tree)
  │     └── never touches or dirties the working tree; works on bare and non-bare repos
  ├── NanoversionClient (binary /v1/... protocol over fetch)
  │     └── lands, server-side 3-way rebases, tree walks, object batching
  └── Watermark ref: bridge/git/<branch> (CAS-updated JSON blob stored in Nanoversion)
        └── tracks (gitSha, nvId) + bounded commit maps -> stateless CI runners, zero sync loops
```

## Quickstart (GitHub Composite Action)

Drop the Composite Action into `.github/workflows/nanoversion-sync.yml`. It automatically installs Bun if not already present, runs the bridge CLI using your repository's `GITHUB_TOKEN`, and exposes `status`, `nv_id`, `git_sha`, and `result_json` outputs:

```yaml
name: Bidirectional Nanoversion Sync

on:
  push:
    branches: [main]
  schedule:
    - cron: "*/10 * * * *"

permissions:
  contents: write
  pull-requests: write

jobs:
  sync:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
      - id: bridge
        uses: nanocodexyz/nanoversion/sdk/bridge@v0.2.0
        with:
          nv-url: https://nanoversion.nanocode.xyz/my-repo
          command: sync
          strategy: nanoversion-rebase
          conflict-branch: nv/conflict-main
```

### Multi-Branch Sync in GitHub Actions

Sync `main` and all `agent/*` branches across Git and Nanoversion in a single step (internal `bridge/*` and `nv/*` refs are automatically ignored, and a conflict on one branch never blocks the others):

```yaml
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
      - id: bridge
        uses: nanocodexyz/nanoversion/sdk/bridge@v0.2.0
        with:
          nv-url: https://nanoversion.nanocode.xyz/my-repo
          command: sync-branches
          patterns: main,agent/*
          strategy: pr-branch
          push: "true"
```

### Composite Action Outputs

| Output | Description |
| --- | --- |
| `status` | Outcome status (`up-to-date`, `synced`, `git-to-nv`, `nv-to-git`, `reconciled`, `pr-branch`, `conflict`, `partial-conflict`, `dry-run`) |
| `nv_id` | Resulting Nanoversion changeset ID (empty when syncing multiple branches) |
| `git_sha` | Resulting Git commit SHA (empty when syncing multiple branches) |
| `result_json` | Full structured JSON result returned by the bridge CLI |

Ready-to-copy workflow templates live in `sdk/bridge/examples/workflows/`:

- `git-to-nanoversion.yml` — mirror pushes from GitHub into Nanoversion.
- `nanoversion-to-git-pr.yml` — export Nanoversion changesets to a `nv/main` branch and open/update a GitHub PR.
- `bidirectional-sync.yml` — two-way sync using server-side 3-way rebase with automatic conflict PR fallback.
- `multi-branch-sync.yml` — discover and sync multiple branch patterns (`main,agent/*`) with per-branch PR exports.

## Programmatic TypeScript SDK Usage

Use the TypeScript SDK directly when you need custom path filters, commit message transforms, progress hooks, or custom orchestration:

```ts
import {
  BridgeConflictError,
  GitHubBridge,
  NanoversionClient,
  openPullRequest,
} from "@nanoversion/bridge";

const bridge = new GitHubBridge({
  client: new NanoversionClient({
    url: "https://nanoversion.nanocode.xyz/my-repo",
    token: process.env.NV_TOKEN, // optional, for auth-enabled self-hosted servers
  }),
  git: process.cwd(),
  branch: "main",
  nvRef: "main",
  remote: "origin",
  pathFilter: (path) => !path.startsWith(".env") && !path.startsWith("dist/"),
  transformMessage: (msg, ctx) =>
    ctx.direction === "nv-to-git" ? `[nv] ${msg}` : msg,
  onProgress: (ev) => console.error(`[${ev.phase}] ${ev.message}`),
});

try {
  const result = await bridge.syncBidirectional({
    strategy: "nanoversion-rebase",
    conflictBranch: "nv/conflict-main",
    push: true,
  });

  if (result.status === "conflict" && result.conflictBranch) {
    await openPullRequest({
      repository: process.env.GITHUB_REPOSITORY!,
      token: process.env.GITHUB_TOKEN!,
      head: result.conflictBranch,
      base: "main",
      title: "Resolve Nanoversion sync conflict",
      body: `Conflicting paths: ${result.conflictPaths?.join(", ")}`,
    });
  }
} catch (err) {
  if (err instanceof BridgeConflictError) {
    console.error("Same-line conflict on:", err.paths);
  }
  throw err;
}
```

### Multi-Branch Pattern Sync (`syncBranches`)

```ts
import { syncBranches } from "@nanoversion/bridge";

const report = await syncBranches({
  client: "https://nanoversion.nanocode.xyz/my-repo",
  token: process.env.NV_TOKEN,
  git: process.cwd(),
  patterns: ["main", "agent/*"],
  direction: "bidirectional",
  strategy: "nanoversion-rebase",
  conflictBranchPrefix: "nv/conflict-",
  remote: "origin",
  push: true,
});

console.log(report.status, report.summary);
for (const entry of report.branches) {
  if (entry.status === "conflict") {
    console.error(`Conflict on ${entry.branch}: ${entry.conflictPaths?.join(", ")}`);
  }
}
```

`syncBranches` discovers matching branches from Git (local `refs/heads/*` and remote-tracking `refs/remotes/<remote>/*`) and/or Nanoversion refs, always ignores internal `bridge/*` and `nv/*` refs, syncs branches in deterministic sorted order, and isolates conflicts per branch so one conflicting branch never stops the rest from syncing.

### Using `NanoversionClient` directly

```ts
import { NanoversionClient } from "@nanoversion/bridge";

const nv = new NanoversionClient("https://nanoversion.nanocode.xyz/my-repo");
const head = await nv.getRef("main");
const files = await nv.walkTree(head!);
const readme = await nv.readFile(head!, "README.md");
const diff = await nv.diff(fromId, head!);
const blame = await nv.blame(head!, "src/lib.rs");
```

## Conflict Strategies

When both Git and Nanoversion have moved ahead of the last synced watermark:

1. **`nanoversion-rebase` (default):**
   - Stages Git's new commits against the watermark's Nanoversion base changeset.
   - Pre-flight rebases every commit onto the current Nanoversion tip via server-side 3-way merge. Because pre-flight rebase runs before landing, a conflict leaves the Nanoversion ref completely untouched.
   - If the 3-way merge succeeds (disjoint files or non-overlapping edits in the same file), lands the rebased chain onto Nanoversion, exports Nanoversion's diverged commits into Git, and writes a **fast-forward merge commit** on `<branch>` whose tree matches the reconciled Nanoversion tip byte-for-byte. Because it is always a fast-forward on `<branch>`, it never requires force-pushing.
   - On a true same-line conflict, either throws `BridgeConflictError` (with exact conflicting `paths`) or—when `conflictBranch` is set—exports Nanoversion's tip onto `conflictBranch` so CI can open a resolution PR.

2. **`pr-branch`:**
   - Leaves both `<branch>` and `<nvRef>` untouched.
   - Exports Nanoversion's diverged commits onto `prBranch` (default `nv/<branch>`) for human review via GitHub Pull Request.
   - Once the PR merges into `<branch>`, the next sync detects that Nanoversion's changes are already present and reconciles without creating redundant commits.

## Watermark Design & Loop Prevention

GitHub Actions runners start clean on every run, so bridge state is stored in Nanoversion under ref `bridge/git/<branch>` (configurable via `watermarkRef`):

1. The watermark JSON state contains `{ version: 1, branch, nvRef, gitSha, nvId, commitMap, nvToGit, updatedAtMs }`.
2. `commitMap` (`gitSha -> nvId`) and `nvToGit` (`nvId -> gitSha`) are bounded to the most recent 256 pairs so the watermark blob stays small forever.
3. The JSON payload is stored via `POST /v1/blob` and the ref `bridge/git/<branch>` is updated atomically with compare-and-swap (`POST /v1/ref/bridge/git/<branch>`).
4. **Zero sync loops:** when a sync pushes a new Git commit `G'` exported from `N`, it atomically updates the watermark to `(G', N)`. If GitHub triggers a `push` workflow for `G'`, the runner reads the watermark, sees `gitTip === G'` and `nvTip === N`, and exits immediately as `up-to-date`.

## CLI Reference

```text
bun sdk/bridge/src/cli.ts <git-to-nv | nv-to-git | sync | sync-branches | github-actions> [options]

  --nv-url <url>                   Nanoversion repository URL (or NV_URL)
  --nv-token <token>               Optional bearer token (or NV_TOKEN)
  --branch <name>                  Git branch name (default: main)
  --nv-ref <name>                  Nanoversion ref name (default: <branch>)
  --patterns <p1,p2,...>           Comma-separated branch patterns for sync-branches (or NV_PATTERNS)
  --direction <mode>               Direction for sync-branches: git-to-nv | nv-to-git | bidirectional
  --watermark-ref <name>           Watermark ref (default: bridge/git/<branch>)
  --git-dir <path>                 Path to git repository (default: .)
  --remote <name>                  Git remote for --push (default: origin)
  --mode <commits|snapshot>        Import mode for git-to-nv (default: commits)
  --strategy <mode>                nanoversion-rebase | pr-branch
  --pr-branch <name>               Target branch for pr-branch strategy (default: nv/<branch>)
  --pr-branch-prefix <prefix>      PR branch prefix for sync-branches (default: nv/)
  --conflict-branch <name>         Export Nanoversion tip here on conflict
  --conflict-branch-prefix <pfx>   Conflict branch prefix for sync-branches (e.g. nv/conflict-)
  --target-branch <name>           Target Git branch for nv-to-git (default: <branch>)
  --push                           Push updated Git branch(es) to --remote
  --force-push                     Force-push when updating a PR branch
  --open-pr                        Open/update GitHub PRs via GITHUB_TOKEN on PR/conflict exports
  --fail-on-conflict               Exit with code 2 when sync-branches encounters conflicts
  --dry-run                        Plan sync without mutating Git or Nanoversion
  --json                           Print structured JSON result
```

Example multi-branch CLI invocation:

```bash
bun sdk/bridge/src/cli.ts sync-branches \
  --nv-url https://nanoversion.nanocode.xyz/my-repo \
  --patterns main,agent/* \
  --strategy pr-branch \
  --push \
  --json
```

## Local Verification

```bash
cd sdk/bridge
bun install
bun x tsc --noEmit
bun test
bun test/sim.ts
```
