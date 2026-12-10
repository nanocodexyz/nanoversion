#!/usr/bin/env bun
import {
  BridgeConflictError,
  type DivergenceStrategy,
  GitHubBridge,
  type ImportMode,
  runFromGitHubActions,
} from "./bridge.ts";
import { NanoversionClient } from "./client.ts";
import { GitRepo } from "./git.ts";

const USAGE = `usage:
  nanoversion-bridge <git-to-nv | nv-to-git | sync | github-actions> [options]

options:
  --nv-url <url>             Nanoversion repository URL (or NV_URL env)
  --nv-token <token>         Optional bearer token (or NV_TOKEN env)
  --branch <name>            Git branch name (default: main)
  --nv-ref <name>            Nanoversion ref name (default: <branch>)
  --watermark-ref <name>     Watermark ref (default: bridge/git/<branch>)
  --git-dir <path>           Path to git repository (default: .)
  --remote <name>            Git remote name for --push (default: origin)
  --mode <commits|snapshot>  Git-to-NV import mode (default: commits)
  --strategy <mode>          Divergence strategy: nanoversion-rebase | pr-branch
  --pr-branch <name>         Target branch for pr-branch strategy (default: nv/<branch>)
  --conflict-branch <name>   Export NV tip here on conflict instead of exiting
  --target-branch <name>     Target git branch for nv-to-git (default: <branch>)
  --push                     Push updated git branch to --remote
  --force-push               Force-push when pushing (for PR branches)
  --dry-run                  Plan sync without modifying git or nanoversion
  --json                     Print result as JSON
  -h, --help                 Show this help
`;

interface ParsedCli {
  command: string;
  flags: Map<string, string | boolean>;
}

function parseArgs(argv: string[]): ParsedCli {
  const args = [...argv];
  let command = "";
  const flags = new Map<string, string | boolean>();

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
      flags.set(token.slice(2, eq), token.slice(eq + 1));
      continue;
    }
    const name = token.slice(2);
    if (
      name === "push" ||
      name === "force-push" ||
      name === "dry-run" ||
      name === "json"
    ) {
      flags.set(name, true);
      continue;
    }
    const value = args.shift();
    if (value === undefined) {
      throw new Error(`--${name} requires a value`);
    }
    flags.set(name, value);
  }

  return { command, flags };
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

async function main(): Promise<void> {
  const { command, flags } = parseArgs(process.argv.slice(2));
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
  const conflictBranch = stringFlag(flags, "conflict-branch");
  const targetBranch = stringFlag(flags, "target-branch");
  const push = boolFlag(flags, "push");
  const forcePush = boolFlag(flags, "force-push");
  const dryRun = boolFlag(flags, "dry-run");

  if (mode !== "commits" && mode !== "snapshot") {
    throw new Error(`invalid --mode: ${mode} (expected commits or snapshot)`);
  }
  if (strategy !== "nanoversion-rebase" && strategy !== "pr-branch") {
    throw new Error(`invalid --strategy: ${strategy} (expected nanoversion-rebase or pr-branch)`);
  }

  const client = new NanoversionClient({ url: nvUrl, token: nvToken });
  const git = new GitRepo(gitDir);
  const bridge = new GitHubBridge({
    client,
    git,
    branch,
    nvRef,
    watermarkRef,
    remote,
    onProgress: jsonOutput ? undefined : (event) => process.stderr.write(`[${event.phase}] ${event.message}\n`),
  });

  let result: unknown;
  if (command === "git-to-nv") {
    result = await bridge.syncGitToNanoversion({ mode, dryRun });
  } else if (command === "nv-to-git") {
    result = await bridge.syncNanoversionToGit({
      targetBranch,
      push,
      forcePush,
      dryRun,
    });
  } else if (command === "sync") {
    result = await bridge.syncBidirectional({
      mode,
      strategy,
      prBranch,
      conflictBranch,
      push,
      dryRun,
    });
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
