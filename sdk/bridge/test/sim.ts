#!/usr/bin/env bun
import { BridgeConflictError, GitHubBridge } from "../src/bridge.ts";
import type { FileKind, WriteEdit } from "../src/codec.ts";
import {
  type FileEntrySpec,
  assertSnapshotsEqual,
  commitGitEdits,
  createTempGitSetup,
  readGitSnapshot,
  readNvSnapshot,
  startNvServer,
  textBytes,
} from "./harness.ts";

class SplitMix64 {
  private state: bigint;

  constructor(seed: number) {
    this.state = BigInt(seed) & 0xffff_ffff_ffff_ffffn;
  }

  nextU64(): bigint {
    this.state = (this.state + 0x9e3779b97f4a7c15n) & 0xffff_ffff_ffff_ffffn;
    let z = this.state;
    z = ((z ^ (z >> 30n)) * 0xbf58476d1ce4e5b9n) & 0xffff_ffff_ffff_ffffn;
    z = ((z ^ (z >> 27n)) * 0x94d049bb133111ebn) & 0xffff_ffff_ffff_ffffn;
    return (z ^ (z >> 31n)) & 0xffff_ffff_ffff_ffffn;
  }

  int(maxExclusive: number): number {
    if (maxExclusive <= 0) throw new Error(`invalid range: ${maxExclusive}`);
    return Number(this.nextU64() % BigInt(maxExclusive));
  }

  pick<T>(items: readonly T[]): T {
    return items[this.int(items.length)]!;
  }
}

const FILE_POOL = [
  "README.md",
  "src/index.ts",
  "src/util/math.ts",
  "scripts/build.sh",
  "docs/guide.md",
  "links/current",
  "shared.txt",
] as const;

const LINE_COUNT = 20;

interface SimStats {
  seedsRun: number;
  stepsRun: number;
  gitCommits: number;
  nvCommits: number;
  reconciledSyncs: number;
  rebases: number;
  conflictsCaught: number;
  idempotencyChecks: number;
}

function makeInitialSharedLines(): string[] {
  return Array.from({ length: LINE_COUNT }, (_, idx) => `base-line-${idx}`);
}

function parseSharedLines(bytes: Uint8Array | undefined): string[] {
  if (!bytes) return makeInitialSharedLines();
  const lines = new TextDecoder().decode(bytes).split("\n");
  if (lines.length > 0 && lines[lines.length - 1] === "") lines.pop();
  while (lines.length < LINE_COUNT) lines.push(`pad-line-${lines.length}`);
  return lines;
}

function encodeLines(lines: string[]): Uint8Array {
  return textBytes(lines.join("\n") + "\n");
}

function buildRandomEdit(
  rng: SplitMix64,
  side: "git" | "nv",
  step: number,
  currentSnap: Map<string, FileEntrySpec>,
): { path: string; spec: FileEntrySpec | null; label: string } {
  const path = rng.pick(FILE_POOL);
  if (path === "shared.txt") {
    const lines = parseSharedLines(currentSnap.get("shared.txt")?.bytes);
    // Keep line edits mostly disjoint by side, with ~20% overlap chance to exercise real conflict detection
    const overlap = rng.int(5) === 0;
    const lineIdx = overlap
      ? 10
      : side === "git"
        ? rng.int(9)
        : 11 + rng.int(9);
    lines[lineIdx] = `${side}-step-${step}-val-${rng.int(1000)}`;
    return {
      path,
      spec: { kind: "file", bytes: encodeLines(lines) },
      label: `edit shared.txt[${lineIdx}]`,
    };
  }

  const action = rng.int(10);
  if (action < 2 && currentSnap.has(path) && currentSnap.size > 2) {
    return { path, spec: null, label: `delete ${path}` };
  }

  if (path === "links/current") {
    const target = rng.pick(["../README.md", "../src/index.ts", "../docs/guide.md"]);
    return {
      path,
      spec: { kind: "link", bytes: textBytes(target) },
      label: `link ${path} -> ${target}`,
    };
  }

  let kind: FileKind = "file";
  if (path === "scripts/build.sh") {
    kind = rng.int(3) === 0 ? "file" : "exec";
  }
  const content = `${side} step=${step} rand=${rng.int(100_000)}\n`;
  return {
    path,
    spec: { kind, bytes: textBytes(content) },
    label: `put(${kind}) ${path}`,
  };
}

async function runSeed(seed: number, steps: number, stats: SimStats): Promise<void> {
  const rng = new SplitMix64(seed);
  const server = await startNvServer();
  const gitSetup = createTempGitSetup({ bareLocal: true });

  try {
    const bridge = new GitHubBridge({
      client: server.client,
      git: gitSetup.local,
      branch: "main",
      remote: "origin",
    });

    let clockSec = 1_700_000_000 + seed * 10_000;

    // Seed initial repository state on git
    await commitGitEdits(gitSetup.local, {
      branch: "main",
      authorName: "Seed Init",
      authorEmail: "init@example.com",
      timeSec: clockSec,
      message: `seed ${seed} init\n`,
      edits: {
        "README.md": { kind: "file", bytes: textBytes(`# Seed ${seed}\n`) },
        "scripts/build.sh": { kind: "exec", bytes: textBytes("#!/bin/sh\necho ok\n") },
        "links/current": { kind: "link", bytes: textBytes("../README.md") },
        "shared.txt": { kind: "file", bytes: encodeLines(makeInitialSharedLines()) },
      },
      pushRemote: "origin",
    });
    stats.gitCommits++;

    const initSync = await bridge.syncBidirectional({ push: true });
    if (initSync.status !== "git-to-nv") {
      throw new Error(`seed ${seed}: expected initial git-to-nv, got ${initSync.status}`);
    }
    stats.reconciledSyncs++;

    for (let step = 1; step <= steps; step++) {
      stats.stepsRun++;
      clockSec += 60;
      const roll = rng.int(100);

      if (roll < 35) {
        // Git edit
        const gitTip = (await gitSetup.local.revParseCommit("refs/heads/main"))!;
        const snap = await readGitSnapshot(gitSetup.local, gitTip);
        const edit = buildRandomEdit(rng, "git", step, snap);
        await commitGitEdits(gitSetup.local, {
          branch: "main",
          authorName: "Git User",
          authorEmail: "git@example.com",
          timeSec: clockSec,
          message: `git s${seed}.${step}: ${edit.label}\n`,
          edits: { [edit.path]: edit.spec },
          pushRemote: "origin",
        });
        stats.gitCommits++;
      } else if (roll < 70) {
        // Nanoversion edit
        const nvTip = (await server.client.getRef("main"))!;
        const snap = await readNvSnapshot(server.client, nvTip);
        const edit = buildRandomEdit(rng, "nv", step, snap);
        const writeEdit: WriteEdit =
          edit.spec === null
            ? { path: edit.path, content: null }
            : { path: edit.path, content: { kind: edit.spec.kind, bytes: edit.spec.bytes } };
        await server.client.write({
          parent: nvTip,
          author: "NV Agent <nv@example.com>",
          message: `nv s${seed}.${step}: ${edit.label}\n`,
          timeMs: clockSec * 1000,
          edits: [writeEdit],
          land: "main",
        });
        stats.nvCommits++;
      } else {
        // Bidirectional sync + full invariant verification
        const gitBefore = (await gitSetup.local.revParseCommit("refs/heads/main"))!;
        const nvBefore = (await server.client.getRef("main"))!;

        try {
          const res = await bridge.syncBidirectional({
            strategy: "nanoversion-rebase",
            push: true,
          });
          stats.reconciledSyncs++;
          if (res.rebased) stats.rebases++;

          const gitAfter = (await gitSetup.local.revParseCommit("refs/heads/main"))!;
          const remoteAfter = (await gitSetup.remote.revParseCommit("refs/heads/main"))!;
          const nvAfter = (await server.client.getRef("main"))!;

          // Invariant 1: Git branch advanced by fast-forward (never force-pushed)
          if (gitBefore !== gitAfter && !(await gitSetup.local.isAncestor(gitBefore, gitAfter))) {
            throw new Error(
              `seed ${seed} step ${step}: git branch did not fast-forward (${gitBefore} -> ${gitAfter})`,
            );
          }

          // Invariant 2: Remote matches local
          if (remoteAfter !== gitAfter) {
            throw new Error(
              `seed ${seed} step ${step}: remote ${remoteAfter} != local ${gitAfter}`,
            );
          }

          // Invariant 3: Byte-for-byte content + mode equality between Git and Nanoversion
          const gitSnap = await readGitSnapshot(gitSetup.local, gitAfter);
          const nvSnap = await readNvSnapshot(server.client, nvAfter);
          assertSnapshotsEqual(gitSnap, nvSnap, `seed=${seed} step=${step}`);

          // Invariant 4: Zero sync loops (immediate repeat is idempotent up-to-date no-op)
          const repeat = await bridge.syncBidirectional({
            strategy: "nanoversion-rebase",
            push: true,
          });
          stats.idempotencyChecks++;
          if (
            repeat.status !== "up-to-date" ||
            repeat.commitsImported !== 0 ||
            repeat.commitsExported !== 0 ||
            repeat.gitSha !== gitAfter ||
            repeat.nvId !== nvAfter
          ) {
            throw new Error(
              `seed ${seed} step ${step}: non-idempotent repeat sync: ${JSON.stringify(repeat)}`,
            );
          }
        } catch (err) {
          if (!(err instanceof BridgeConflictError)) throw err;
          stats.conflictsCaught++;

          if (err.paths.length === 0) {
            throw new Error(`seed ${seed} step ${step}: BridgeConflictError had empty paths`);
          }

          // Invariant 5: Atomic conflict refusal — nvRef must remain completely unchanged
          const nvAfterConflict = await server.client.getRef("main");
          if (nvAfterConflict !== nvBefore) {
            throw new Error(
              `seed ${seed} step ${step}: nvRef mutated on conflict (${nvBefore} -> ${nvAfterConflict})`,
            );
          }

          // Verify conflictBranch fallback exports exact NV state
          const fallback = await bridge.syncBidirectional({
            strategy: "nanoversion-rebase",
            conflictBranch: "nv/conflict-main",
            push: true,
          });
          if (fallback.status !== "conflict" || !fallback.conflictBranchSha) {
            throw new Error(`seed ${seed} step ${step}: conflictBranch fallback failed`);
          }
          assertSnapshotsEqual(
            await readGitSnapshot(gitSetup.remote, fallback.conflictBranchSha),
            await readNvSnapshot(server.client, nvBefore),
            `seed=${seed} step=${step} conflictBranch`,
          );

          // Resolve the conflict on git by adopting NV's versions of the conflicting paths, then verify sync succeeds
          const nvSnap = await readNvSnapshot(server.client, nvBefore);
          const resolutionEdits: Record<string, FileEntrySpec | null> = {};
          for (const conflictPath of err.paths) {
            resolutionEdits[conflictPath] = nvSnap.get(conflictPath) ?? null;
          }
          clockSec += 1;
          await commitGitEdits(gitSetup.local, {
            branch: "main",
            authorName: "Conflict Resolver",
            authorEmail: "resolver@example.com",
            timeSec: clockSec,
            message: `resolve conflict on ${err.paths.join(", ")}\n`,
            edits: resolutionEdits,
            pushRemote: "origin",
          });
          stats.gitCommits++;

          const resolved = await bridge.syncBidirectional({
            strategy: "nanoversion-rebase",
            push: true,
          });
          stats.reconciledSyncs++;
          if (resolved.rebased) stats.rebases++;
          assertSnapshotsEqual(
            await readGitSnapshot(gitSetup.local, resolved.gitSha!),
            await readNvSnapshot(server.client, resolved.nvId!),
            `seed=${seed} step=${step} post-resolution`,
          );
        }
      }
    }

    // Final reconciliation check at end of seed (resolving any conflict if final state diverged on same line)
    try {
      const finalSync = await bridge.syncBidirectional({ strategy: "nanoversion-rebase", push: true });
      stats.reconciledSyncs++;
      if (finalSync.rebased) stats.rebases++;
      assertSnapshotsEqual(
        await readGitSnapshot(gitSetup.local, finalSync.gitSha!),
        await readNvSnapshot(server.client, finalSync.nvId!),
        `seed=${seed} final`,
      );
      const finalRepeat = await bridge.syncBidirectional({ strategy: "nanoversion-rebase", push: true });
      stats.idempotencyChecks++;
      if (finalRepeat.status !== "up-to-date") {
        throw new Error(`seed ${seed} final repeat not up-to-date: ${finalRepeat.status}`);
      }
    } catch (err) {
      if (err instanceof BridgeConflictError) {
        stats.conflictsCaught++;
      } else {
        throw err;
      }
    }

    stats.seedsRun++;
  } finally {
    await server.stop();
    gitSetup.cleanup();
  }
}

function parseSimArgs(argv: string[]): { seeds: number[]; steps: number } {
  let singleSeed: number | null = null;
  let count = 20;
  let steps = 15;

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    if (arg === "--seed" && argv[i + 1]) {
      singleSeed = Number.parseInt(argv[++i]!, 10);
    } else if (arg === "--seeds" && argv[i + 1]) {
      count = Number.parseInt(argv[++i]!, 10);
    } else if (arg === "--steps" && argv[i + 1]) {
      steps = Number.parseInt(argv[++i]!, 10);
    }
  }

  const seeds =
    singleSeed !== null
      ? [singleSeed]
      : Array.from({ length: count }, (_, idx) => idx + 1);
  return { seeds, steps };
}

async function main(): Promise<void> {
  const { seeds, steps } = parseSimArgs(process.argv.slice(2));
  const started = performance.now();
  const stats: SimStats = {
    seedsRun: 0,
    stepsRun: 0,
    gitCommits: 0,
    nvCommits: 0,
    reconciledSyncs: 0,
    rebases: 0,
    conflictsCaught: 0,
    idempotencyChecks: 0,
  };

  for (const seed of seeds) {
    try {
      await runSeed(seed, steps, stats);
    } catch (err) {
      console.error(`SIM FAILURE on --seed ${seed}: ${err instanceof Error ? err.stack ?? err.message : String(err)}`);
      process.exit(1);
    }
  }

  const elapsedMs = Math.round(performance.now() - started);
  console.log(
    `bridge sim PASS: ${stats.seedsRun} seeds x ${steps} steps (${stats.stepsRun} steps, ${stats.gitCommits} git commits, ${stats.nvCommits} nv commits, ${stats.reconciledSyncs} syncs, ${stats.rebases} rebases, ${stats.conflictsCaught} conflicts caught, ${stats.idempotencyChecks} zero-loop checks) in ${elapsedMs}ms`,
  );
}

await main();
