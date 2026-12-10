#!/usr/bin/env bun
import {
  type BidirectionalSyncResult,
  BridgeConflictError,
  type DivergenceStrategy,
  GitHubBridge,
  type ImportMode,
  type NvToGitResult,
  type OpenPullRequestResult,
  type SyncBranchesResult,
  type SyncDirection,
  openPullRequest,
  runFromGitHubActions,
  syncBranches,
} from "./bridge.ts";
import { NanoversionClient } from "./client.ts";
import { GitRepo } from "./git.ts";

const USAGE = `usage:
  nanoversion-bridge <git-to-nv | nv-to-git | sync | sync-branches | github-actions> [options]

options:
  --nv-url <url>                   Nanoversion repository URL (or NV_URL env)
  --nv-token <token>               Optional bearer token (or NV_TOKEN env)
  --branch <name>                  Git branch name (default: main)
  --nv-ref <name>                  Nanoversion ref name (default: <branch>)
  --patterns <p1,p2,...>           Comma-separated branch patterns for sync-branches (or NV_PATTERNS env)
  --direction <mode>               Sync direction for sync-branches: git-to-nv | nv-to-git | bidirectional
  --watermark-ref <name>           Watermark ref (default: bridge/git/<branch>)
  --git-dir <path>                 Path to git repository (default: .)
  --remote <name>                  Git remote name for --push (default: origin)
  --mode <commits|snapshot>        Git-to-NV import mode (default: commits)
  --strategy <mode>                Divergence strategy: nanoversion-rebase | pr-branch
  --pr-branch <name>               Target branch for pr-branch strategy (default: nv/<branch>)
  --pr-branch-prefix <prefix>      PR branch prefix for sync-branches (default: nv/)
  --conflict-branch <name>         Export NV tip here on conflict instead of exiting
  --conflict-branch-prefix <pfx>   Conflict branch prefix for sync-branches (e.g. nv/conflict-)
  --target-branch <name>           Target git branch for nv-to-git (default: <branch>)
  --push                           Push updated git branch(es) to --remote
  --force-push                     Force-push when pushing (for PR branches)
  --open-pr                        Open/update GitHub PRs via GITHUB_TOKEN when exporting PR/conflict branches
  --fail-on-conflict               Exit with code 2 if sync-branches encounters any conflict
  --dry-run                        Plan sync without modifying git or nanoversion
  --json                           Print result as JSON
  -h, --help                       Show this help
`;

const BOOLEAN_FLAGS = new Set([
  "push",
  "force-push",
  "dry-run",
  "json",
  "open-pr",
  "fail-on-conflict",
]);

interface ParsedCli {
  command: string;
  flags: Map<string, string | boolean>;
  multiFlags: Map<string, string[]>;
}

function parseArgs(argv: string[]): ParsedCli {
  const args = [...argv];
  let command = "";
  const flags = new Map<string, string | boolean>();
  const multiFlags = new Map<string, string[]>();

  const recordValue = (name: string, value: string): void => {
    flags.set(name, value);
    const list = multiFlags.get(name) ?? [];
    list.push(value);
    multiFlags.set(name, list);
  };

  while (args.length > 0) {
    const token = args.shift()!;
    if (token === "-h" || token === "--help") {
      flags.set("help", true);
      continue;
    }
    if (!token.startsWith("--")) {
      if (!command) {
        command = token;
        continue;
      }
      throw new Error(`unexpected positional argument: ${token}`);
    }
    const eq = token.indexOf("=");
    if (eq >= 0) {
      recordValue(token.slice(2, eq), token.slice(eq + 1));
      continue;
    }
    const name = token.slice(2);
    if (BOOLEAN_FLAGS.has(name)) {
      flags.set(name, true);
      continue;
    }
    const value = args.shift();
    if (value === undefined) {
      throw new Error(`--${name} requires a value`);
    }
    recordValue(name, value);
  }

  return { command, flags, multiFlags };
}

function stringFlag(flags: Map<string, string | boolean>, name: string): string | undefined {
  const value = flags.get(name);
  return typeof value === "string" ? value : undefined;
}

function boolFlag(flags: Map<string, string | boolean>, name: string): boolean {
  const value = flags.get(name);
  if (typeof value === "boolean") return value;
  if (typeof value === "string") return value === "true" || value === "1";
  return false;
}

function parsePatterns(multiFlags: Map<string, string[]>): string[] {
  const rawValues = multiFlags.get("patterns");
  const sources = rawValues && rawValues.length > 0 ? rawValues : process.env.NV_PATTERNS ? [process.env.NV_PATTERNS] : [];
  const patterns: string[] = [];
  for (const raw of sources) {
    for (const part of raw.split(",")) {
      const trimmed = part.trim();
      if (trimmed.length > 0) patterns.push(trimmed);
    }
  }
  return patterns;
}

async function maybeOpenPullRequestForSingle(
  result: NvToGitResult | BidirectionalSyncResult,
  branch: string,
  nvRef: string,
): Promise<OpenPullRequestResult | undefined> {
  const repository = process.env.GITHUB_REPOSITORY;
  const token = process.env.GITHUB_TOKEN;
  if (!repository || !token) return undefined;

  if (result.direction === "bidirectional" && result.status === "pr-branch" && result.prBranch) {
    return openPullRequest({
      repository,
      token,
      head: result.prBranch,
      base: branch,
      title: `Sync nanoversion ${nvRef} into ${branch}`,
      body: `Exported ${result.commitsExported} changeset(s) from nanoversion ref \`${nvRef}\` (tip \`${result.nvId?.slice(0, 12)}\`).`,
      apiUrl: process.env.GITHUB_API_URL,
    });
  }
  if (result.direction === "bidirectional" && result.status === "conflict" && result.conflictBranch) {
    const paths = (result.conflictPaths ?? []).map((p) => `- \`${p}\``).join("\n");
    return openPullRequest({
      repository,
      token,
      head: result.conflictBranch,
      base: branch,
      title: `Resolve nanoversion ${nvRef} conflict with ${branch}`,
      body: `Automatic 3-way rebase conflicted on the following path(s):\n\n${paths}\n\nNanoversion tip \`${result.nvId?.slice(0, 12)}\` has been exported to \`${result.conflictBranch}\` for manual resolution.`,
      apiUrl: process.env.GITHUB_API_URL,
    });
  }
  if (
    result.direction === "nv-to-git" &&
    result.status === "synced" &&
    result.targetBranch !== branch &&
    result.commitsExported > 0
  ) {
    return openPullRequest({
      repository,
      token,
      head: result.targetBranch,
      base: branch,
      title: `Sync nanoversion ${nvRef} into ${branch}`,
      body: `Exported ${result.commitsExported} changeset(s) from nanoversion ref \`${nvRef}\` (tip \`${result.nvId?.slice(0, 12)}\`).`,
      apiUrl: process.env.GITHUB_API_URL,
    });
  }
  return undefined;
}

async function maybeOpenPullRequestsForBranches(
  result: SyncBranchesResult,
  git: GitRepo,
): Promise<void> {
  const repository = process.env.GITHUB_REPOSITORY;
  const token = process.env.GITHUB_TOKEN;
  if (!repository || !token) return;

  for (const entry of result.branches) {
    if (entry.status === "pr-branch" && entry.prBranch) {
      const baseExists = (await git.revParseCommit(`refs/heads/${entry.branch}`)) !== null;
      if (!baseExists) continue;
      entry.pullRequest = await openPullRequest({
        repository,
        token,
        head: entry.prBranch,
        base: entry.branch,
        title: `Sync nanoversion ${entry.nvRef} into ${entry.branch}`,
        body: `Exported ${entry.commitsExported} changeset(s) from nanoversion ref \`${entry.nvRef}\` (tip \`${entry.nvId?.slice(0, 12)}\`).`,
        apiUrl: process.env.GITHUB_API_URL,
      });
    } else if (entry.status === "conflict" && entry.conflictBranch) {
      const baseExists = (await git.revParseCommit(`refs/heads/${entry.branch}`)) !== null;
      if (!baseExists) continue;
      const paths = (entry.conflictPaths ?? []).map((p) => `- \`${p}\``).join("\n");
      entry.pullRequest = await openPullRequest({
        repository,
        token,
        head: entry.conflictBranch,
        base: entry.branch,
        title: `Resolve nanoversion ${entry.nvRef} conflict with ${entry.branch}`,
        body: `Automatic 3-way rebase conflicted on the following path(s):\n\n${paths}\n\nNanoversion tip \`${entry.nvId?.slice(0, 12)}\` has been exported to \`${entry.conflictBranch}\` for manual resolution.`,
        apiUrl: process.env.GITHUB_API_URL,
      });
    }
  }
}

async function main(): Promise<void> {
  const { command, flags, multiFlags } = parseArgs(process.argv.slice(2));
  if (flags.get("help") || !command) {
    process.stdout.write(USAGE);
    process.exit(command ? 0 : 1);
  }

  const jsonOutput = boolFlag(flags, "json");

  if (command === "github-actions") {
    const result = await runFromGitHubActions({
      onProgress: jsonOutput ? undefined : (event) => process.stderr.write(`[${event.phase}] ${event.message}\n`),
    });
    if (jsonOutput) {
      process.stdout.write(JSON.stringify(result, null, 2) + "\n");
    } else {
      process.stdout.write(`status=${result.sync.status} branch=${result.sync.branch} nvRef=${result.sync.nvRef}\n`);
      if (result.pullRequest) {
        process.stdout.write(`pr=#${result.pullRequest.number} ${result.pullRequest.url}\n`);
      }
    }
    return;
  }

  const nvUrl = stringFlag(flags, "nv-url") ?? process.env.NV_URL;
  if (!nvUrl) {
    throw new Error("--nv-url (or NV_URL env var) is required");
  }
  const nvToken = stringFlag(flags, "nv-token") ?? process.env.NV_TOKEN;
  const branch = stringFlag(flags, "branch") ?? "main";
  const nvRef = stringFlag(flags, "nv-ref") ?? branch;
  const watermarkRef = stringFlag(flags, "watermark-ref");
  const gitDir = stringFlag(flags, "git-dir") ?? ".";
  const remote = stringFlag(flags, "remote") ?? "origin";
  const mode = (stringFlag(flags, "mode") ?? "commits") as ImportMode;
  const strategy = (stringFlag(flags, "strategy") ?? "nanoversion-rebase") as DivergenceStrategy;
  const prBranch = stringFlag(flags, "pr-branch");
  const prBranchPrefix = stringFlag(flags, "pr-branch-prefix");
  const conflictBranch = stringFlag(flags, "conflict-branch");
  const conflictBranchPrefix = stringFlag(flags, "conflict-branch-prefix");
  const targetBranch = stringFlag(flags, "target-branch");
  const push = boolFlag(flags, "push");
  const forcePush = boolFlag(flags, "force-push");
  const dryRun = boolFlag(flags, "dry-run");
  const openPr = boolFlag(flags, "open-pr");
  const failOnConflict = boolFlag(flags, "fail-on-conflict");

  if (mode !== "commits" && mode !== "snapshot") {
    throw new Error(`invalid --mode: ${mode} (expected commits or snapshot)`);
  }
  if (strategy !== "nanoversion-rebase" && strategy !== "pr-branch") {
    throw new Error(`invalid --strategy: ${strategy} (expected nanoversion-rebase or pr-branch)`);
  }

  const client = new NanoversionClient({ url: nvUrl, token: nvToken });
  const git = new GitRepo(gitDir);
  const onProgress = jsonOutput
    ? undefined
    : (event: { phase: string; message: string }) => process.stderr.write(`[${event.phase}] ${event.message}\n`);

  if (command === "sync-branches") {
    const patterns = parsePatterns(multiFlags);
    if (patterns.length === 0) {
      throw new Error("--patterns (or NV_PATTERNS env var) is required for sync-branches");
    }
    const direction = (stringFlag(flags, "direction") ?? process.env.NV_DIRECTION ?? "bidirectional") as SyncDirection;
    if (direction !== "git-to-nv" && direction !== "nv-to-git" && direction !== "bidirectional") {
      throw new Error(`invalid --direction: ${direction} (expected git-to-nv, nv-to-git, or bidirectional)`);
    }

    const result = await syncBranches({
      client,
      git,
      patterns,
      direction,
      mode,
      strategy,
      prBranchPrefix,
      conflictBranchPrefix,
      remote,
      push,
      forcePush,
      dryRun,
      onProgress,
    });

    if (openPr && !dryRun) {
      await maybeOpenPullRequestsForBranches(result, git);
    }

    if (jsonOutput) {
      process.stdout.write(JSON.stringify(result, null, 2) + "\n");
    } else {
      process.stdout.write(JSON.stringify(result) + "\n");
    }

    if (failOnConflict && result.summary.conflicts > 0) {
      process.exit(2);
    }
    return;
  }

  const bridge = new GitHubBridge({
    client,
    git,
    branch,
    nvRef,
    watermarkRef,
    remote,
    onProgress,
  });

  let result: unknown;
  if (command === "git-to-nv") {
    result = await bridge.syncGitToNanoversion({ mode, dryRun });
  } else if (command === "nv-to-git") {
    const nvRes = await bridge.syncNanoversionToGit({
      targetBranch,
      push,
      forcePush,
      dryRun,
    });
    const pullRequest = openPr && !dryRun ? await maybeOpenPullRequestForSingle(nvRes, branch, nvRef) : undefined;
    result = pullRequest ? { ...nvRes, pullRequest } : nvRes;
  } else if (command === "sync") {
    const syncRes = await bridge.syncBidirectional({
      mode,
      strategy,
      prBranch,
      conflictBranch,
      push,
      dryRun,
    });
    const pullRequest = openPr && !dryRun ? await maybeOpenPullRequestForSingle(syncRes, branch, nvRef) : undefined;
    result = pullRequest ? { ...syncRes, pullRequest } : syncRes;
  } else {
    throw new Error(`unknown command: ${command}\n\n${USAGE}`);
  }

  if (jsonOutput) {
    process.stdout.write(JSON.stringify(result, null, 2) + "\n");
  } else {
    process.stdout.write(JSON.stringify(result) + "\n");
  }
}

main().catch((err) => {
  if (err instanceof BridgeConflictError) {
    process.stderr.write(`conflict: ${err.message}\n`);
    process.exit(2);
  }
  process.stderr.write(`error: ${err instanceof Error ? err.message : String(err)}\n`);
  process.exit(1);
});
