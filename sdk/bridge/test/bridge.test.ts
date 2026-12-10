import { afterEach, describe, expect, test } from "bun:test";
import { spawn, spawnSync } from "node:child_process";
import { createServer } from "node:http";
import { resolve } from "node:path";
import {
  BridgeConflictError,
  type BridgeProgressEvent,
  GitHubBridge,
  discoverBranches,
  isInternalBridgeRef,
  matchBranchPattern,
  openPullRequest,
  readWatermark,
  runFromGitHubActions,
  syncBranches,
} from "../src/bridge.ts";
import { ConflictError, NanoversionClient } from "../src/client.ts";
import {
  type RunningNvServer,
  type TempGitSetup,
  assertSnapshotsEqual,
  commitGitEdits,
  createTempGitSetup,
  readGitSnapshot,
  readNvSnapshot,
  startNvServer,
  textBytes,
} from "./harness.ts";

const activeServers: RunningNvServer[] = [];
const activeCleanups: Array<() => void> = [];

async function setupEnv(opts?: { bareLocal?: boolean }) {
  const server = await startNvServer();
  activeServers.push(server);
  const gitSetup = createTempGitSetup(opts);
  activeCleanups.push(gitSetup.cleanup);
  return { server, gitSetup };
}

afterEach(async () => {
  while (activeServers.length > 0) {
    await activeServers.pop()!.stop();
  }
  while (activeCleanups.length > 0) {
    activeCleanups.pop()!();
  }
});

describe("NanoversionClient wire protocol", () => {
  test("exercises all /v1 endpoints against real nv-server", async () => {
    const { server } = await setupEnv();
    const nv = server.client;

    expect(await nv.health()).toBe(true);
    expect(await nv.getRef("main")).toBeNull();
    expect(await nv.listRefs()).toEqual([]);

    const w1 = await nv.write({
      parent: null,
      author: "Alice <alice@example.com>",
      message: "initial commit",
      timeMs: 1_700_000_000_000,
      edits: [
        { path: "README.md", content: { kind: "file", bytes: textBytes("line1\nline2\nline3\nline4\nline5\n") } },
        { path: "bin/run.sh", content: { kind: "exec", bytes: textBytes("#!/bin/sh\necho hi\n") } },
        { path: "latest", content: { kind: "link", bytes: textBytes("README.md") } },
      ],
      land: "main",
    });
    const c1 = w1.landed!.changeset;
    expect(await nv.getRef("main")).toBe(c1);
    expect(await nv.listRefs("ma")).toEqual([{ name: "main", id: c1 }]);

    const cs1 = await nv.getChangeset(c1);
    expect(cs1.author).toBe("Alice <alice@example.com>");
    expect(cs1.message).toBe("initial commit");
    expect(cs1.changes.length).toBe(3);

    const rootTree = await nv.getRootTree(c1);
    const treeEntries = await nv.getTree(rootTree);
    expect(treeEntries.map((e) => e.name)).toEqual(["README.md", "bin", "latest"]);

    const walked = await nv.walkTree(c1);
    expect(walked.map((e) => [e.path, e.kind])).toEqual([
      ["README.md", "file"],
      ["bin/run.sh", "exec"],
      ["latest", "link"],
    ]);

    const readmeBytes = await nv.readFile(c1, "README.md");
    expect(new TextDecoder().decode(readmeBytes!)).toBe("line1\nline2\nline3\nline4\nline5\n");
    expect(await nv.readFile(c1, "missing.txt")).toBeNull();

    const blobFromTree = await nv.getBlob(walked[0]!.blob);
    expect(blobFromTree).toEqual(readmeBytes!);

    const w2 = await nv.write({
      parent: c1,
      author: "Bob <bob@example.com>",
      message: "update readme",
      timeMs: 1_700_000_060_000,
      edits: [
        { path: "README.md", content: { kind: "file", bytes: textBytes("line1\nline2-bob\nline3\nline4\nline5\n") } },
      ],
      land: "main",
    });
    const c2 = w2.landed!.changeset;

    expect(await nv.isAncestor(c1, c2)).toBe(true);
    expect(await nv.isAncestor(c2, c1)).toBe(false);
    expect(await nv.mergeBase(c1, c2)).toBe(c1);

    const diffChanges = await nv.diff(c1, c2);
    expect(diffChanges.length).toBe(1);
    expect(diffChanges[0]!.path).toBe("README.md");

    const hist = await nv.history(c2, "README.md", 10);
    expect(hist).toEqual([c2, c1]);

    const blame = await nv.blame(c2, "README.md");
    expect(blame).toEqual([
      { start: 0, count: 1, end: 1, changeset: c1 },
      { start: 1, count: 1, end: 2, changeset: c2 },
      { start: 2, count: 3, end: 5, changeset: c1 },
    ]);

    // Branch + merge + rebase + conflict check
    const w3 = await nv.write({
      parent: c1,
      author: "Carol <carol@example.com>",
      message: "edit line 5",
      timeMs: 1_700_000_120_000,
      edits: [
        { path: "README.md", content: { kind: "file", bytes: textBytes("line1\nline2\nline3\nline4\nline5-carol\n") } },
      ],
      land: null,
    });
    const rebased = await nv.rebase(w3.changeset, c2);
    const mergedText = new TextDecoder().decode((await nv.readFile(rebased, "README.md"))!);
    expect(mergedText).toBe("line1\nline2-bob\nline3\nline4\nline5-carol\n");

    const mergeId = await nv.merge({
      ours: c2,
      theirs: w3.changeset,
      author: "Carol <carol@example.com>",
      message: "merge",
      timeMs: 1_700_000_180_000,
    });
    expect((await nv.getChangeset(mergeId)).parents).toEqual([c2, w3.changeset]);

    // True conflict on line 2
    const wConflict = await nv.write({
      parent: c1,
      author: "Dave <dave@example.com>",
      message: "conflicting line 2",
      timeMs: 1_700_000_200_000,
      edits: [
        { path: "README.md", content: { kind: "file", bytes: textBytes("line1\nline2-dave\nline3\nline4\nline5\n") } },
      ],
      land: null,
    });
    await expect(nv.rebase(wConflict.changeset, c2)).rejects.toBeInstanceOf(ConflictError);
    try {
      await nv.rebase(wConflict.changeset, c2);
    } catch (err) {
      expect(err).toBeInstanceOf(ConflictError);
      expect((err as ConflictError).paths).toEqual(["README.md"]);
    }

    // CAS ref operations
    const blobHash = await nv.putBlob(textBytes('{"ok":true}'));
    expect(await nv.compareAndSwap("bridge/test", null, blobHash)).toBe(true);
    expect(await nv.compareAndSwap("bridge/test", null, blobHash)).toBe(false);
    expect(await nv.getRef("bridge/test")).toBe(blobHash);
  });
});

describe("GitHubBridge sync modes", () => {
  test("initial import & incremental git-to-nv (commits + snapshot) with modes, symlinks, binary, deletions", async () => {
    const { server, gitSetup } = await setupEnv();
    const bridge = new GitHubBridge({
      client: server.client,
      git: gitSetup.local,
      branch: "main",
      remote: "origin",
    });

    const binaryPayload = new Uint8Array([0, 1, 2, 255, 0, 42, 128, 10, 13]);
    const g1 = await commitGitEdits(gitSetup.local, {
      branch: "main",
      authorName: "Alice",
      authorEmail: "alice@example.com",
      timeSec: 1_700_000_000,
      message: "initial commit\n",
      edits: {
        "README.md": { kind: "file", bytes: textBytes("hello\n") },
        "scripts/deploy.sh": { kind: "exec", bytes: textBytes("#!/bin/sh\nexit 0\n") },
        "docs/link": { kind: "link", bytes: textBytes("../README.md") },
        "assets/data.bin": { kind: "file", bytes: binaryPayload },
      },
    });
    const g2 = await commitGitEdits(gitSetup.local, {
      branch: "main",
      authorName: "Bob",
      authorEmail: "bob@example.com",
      timeSec: 1_700_000_100,
      message: "add file and delete readme\n",
      edits: {
        "src/app.ts": { kind: "file", bytes: textBytes("export const x = 1;\n") },
        "README.md": null,
      },
    });

    const r1 = await bridge.syncGitToNanoversion({ mode: "commits" });
    expect(r1.status).toBe("synced");
    expect(r1.commitsImported).toBe(2);
    expect(r1.gitSha).toBe(g2);

    assertSnapshotsEqual(
      await readGitSnapshot(gitSetup.local, g2),
      await readNvSnapshot(server.client, r1.nvId),
      "after initial commits import",
    );

    // Check watermark and idempotency
    const wm = await bridge.readWatermark();
    expect(wm.state?.gitSha).toBe(g2);
    expect(wm.state?.nvId).toBe(r1.nvId);
    expect(wm.state?.commitMap[g1]).toBeDefined();
    expect(wm.state?.commitMap[g2]).toBe(r1.nvId);

    const repeat = await bridge.syncGitToNanoversion();
    expect(repeat.status).toBe("up-to-date");
    expect(repeat.commitsImported).toBe(0);

    // Incremental snapshot mode
    const g3 = await commitGitEdits(gitSetup.local, {
      branch: "main",
      timeSec: 1_700_000_200,
      message: "c3\n",
      edits: { "a.txt": { kind: "file", bytes: textBytes("a\n") } },
    });
    const g4 = await commitGitEdits(gitSetup.local, {
      branch: "main",
      timeSec: 1_700_000_300,
      message: "c4\n",
      edits: { "b.txt": { kind: "file", bytes: textBytes("b\n") } },
    });
    const r2 = await bridge.syncGitToNanoversion({ mode: "snapshot" });
    expect(r2.status).toBe("synced");
    expect(r2.commitsImported).toBe(1);
    expect(r2.gitSha).toBe(g4);
    expect(g3).not.toBe(g4);

    assertSnapshotsEqual(
      await readGitSnapshot(gitSetup.local, g4),
      await readNvSnapshot(server.client, r2.nvId),
      "after incremental snapshot",
    );

    // Working tree must remain completely untouched by git-to-nv sync
    const checkout = spawnSync("git", ["checkout", "-f", "main"], {
      cwd: gitSetup.localDir,
      encoding: "utf-8",
    });
    expect(checkout.status).toBe(0);
    await bridge.syncGitToNanoversion();
    const status = spawnSync("git", ["status", "--porcelain"], {
      cwd: gitSetup.localDir,
      encoding: "utf-8",
    });
    expect(status.stdout).toBe("");
  });

  test("nv-to-git exports changesets preserving author, timestamp, message, modes, symlinks, and pushes to bare remote", async () => {
    const { server, gitSetup } = await setupEnv({ bareLocal: true });
    const bridge = new GitHubBridge({
      client: server.client,
      git: gitSetup.local,
      branch: "main",
      remote: "origin",
    });

    const w1 = await server.client.write({
      parent: null,
      author: "Ada Lovelace <ada@example.com>",
      message: "nv commit 1\n",
      timeMs: 1_700_100_000_000,
      edits: [
        { path: "a/b/c.txt", content: { kind: "file", bytes: textBytes("deep\n") } },
        { path: "run.sh", content: { kind: "exec", bytes: textBytes("#!/bin/sh\n") } },
        { path: "sym", content: { kind: "link", bytes: textBytes("a/b/c.txt") } },
      ],
      land: "main",
    });
    const w2 = await server.client.write({
      parent: w1.landed!.changeset,
      author: "Grace Hopper <grace@example.com>",
      message: "nv commit 2\n",
      timeMs: 1_700_100_060_000,
      edits: [
        { path: "a/b/c.txt", content: { kind: "file", bytes: textBytes("deep-v2\n") } },
        { path: "run.sh", content: null },
      ],
      land: "main",
    });

    const exported = await bridge.syncNanoversionToGit({ push: true });
    expect(exported.status).toBe("synced");
    expect(exported.commitsExported).toBe(2);
    expect(exported.pushed).toBe(true);
    expect(exported.nvId).toBe(w2.landed!.changeset);

    const remoteTip = await gitSetup.remote.revParseCommit("refs/heads/main");
    expect(remoteTip).toBe(exported.gitSha);

    const commits = await gitSetup.local.logRange(null, exported.gitSha!);
    expect(commits.length).toBe(2);
    expect(commits[0]!.authorName).toBe("Ada Lovelace");
    expect(commits[0]!.authorEmail).toBe("ada@example.com");
    expect(commits[0]!.authorTimeSec).toBe(1_700_100_000);
    expect(commits[0]!.message).toBe("nv commit 1\n");
    expect(commits[1]!.authorName).toBe("Grace Hopper");
    expect(commits[1]!.parents).toEqual([commits[0]!.sha]);

    assertSnapshotsEqual(
      await readGitSnapshot(gitSetup.remote, remoteTip!),
      await readNvSnapshot(server.client, w2.landed!.changeset),
      "after nv-to-git bare export",
    );

    // Repeat is idempotent no-op
    const repeat = await bridge.syncNanoversionToGit({ push: true });
    expect(repeat.status).toBe("up-to-date");
    expect(repeat.commitsExported).toBe(0);
  });

  test("bidirectional fast-forward both ways and diverged 3-way rebase (multi-commit + same file different lines)", async () => {
    const { server, gitSetup } = await setupEnv();
    const bridge = new GitHubBridge({
      client: server.client,
      git: gitSetup.local,
      branch: "main",
      remote: "origin",
    });

    const baseContent = Array.from({ length: 20 }, (_, i) => `line-${i + 1}`).join("\n") + "\n";
    await commitGitEdits(gitSetup.local, {
      branch: "main",
      timeSec: 1_700_000_000,
      message: "base\n",
      edits: {
        "shared.txt": { kind: "file", bytes: textBytes(baseContent) },
        "keep.txt": { kind: "file", bytes: textBytes("keep\n") },
      },
      pushRemote: "origin",
    });

    // 1. Fast-forward Git -> NV
    const s1 = await bridge.syncBidirectional({ push: true });
    expect(s1.status).toBe("git-to-nv");
    expect(s1.commitsImported).toBe(1);

    // 2. Fast-forward NV -> Git
    const nv1 = await server.client.write({
      parent: s1.nvId!,
      author: "Agent <agent@example.com>",
      message: "nv adds file\n",
      timeMs: 1_700_000_050_000,
      edits: [{ path: "nv-only.txt", content: { kind: "file", bytes: textBytes("from nv\n") } }],
      land: "main",
    });
    const s2 = await bridge.syncBidirectional({ push: true });
    expect(s2.status).toBe("nv-to-git");
    expect(s2.commitsExported).toBe(1);
    expect(s2.nvId).toBe(nv1.landed!.changeset);

    // 3. Diverge BOTH sides!
    // NV edits line 20 of shared.txt + adds from-nv-2.txt
    const nvLines = baseContent.split("\n");
    nvLines[19] = "line-20-nv";
    await server.client.write({
      parent: s2.nvId!,
      author: "Agent <agent@example.com>",
      message: "nv edits line 20\n",
      timeMs: 1_700_000_100_000,
      edits: [
        { path: "shared.txt", content: { kind: "file", bytes: textBytes(nvLines.join("\n")) } },
        { path: "from-nv-2.txt", content: { kind: "file", bytes: textBytes("nv2\n") } },
      ],
      land: "main",
    });

    // Git makes TWO commits: edit line 1 of shared.txt, then edit line 2 of shared.txt + add from-git-2.txt
    const gitLines1 = baseContent.split("\n");
    gitLines1[0] = "line-1-git";
    await commitGitEdits(gitSetup.local, {
      branch: "main",
      timeSec: 1_700_000_110,
      message: "git edits line 1\n",
      edits: {
        "shared.txt": { kind: "file", bytes: textBytes(gitLines1.join("\n")) },
      },
    });
    const gitLines2 = [...gitLines1];
    gitLines2[1] = "line-2-git";
    const gitTipBeforeSync = await commitGitEdits(gitSetup.local, {
      branch: "main",
      timeSec: 1_700_000_120,
      message: "git edits line 2\n",
      edits: {
        "shared.txt": { kind: "file", bytes: textBytes(gitLines2.join("\n")) },
        "from-git-2.txt": { kind: "file", bytes: textBytes("git2\n") },
      },
      pushRemote: "origin",
    });

    const s3 = await bridge.syncBidirectional({ strategy: "nanoversion-rebase", push: true });
    expect(s3.status).toBe("reconciled");
    expect(s3.rebased).toBe(true);
    expect(s3.pushed).toBe(true);
    expect(s3.commitsImported).toBe(2);

    // Git advanced by fast-forward (old git tip is ancestor of new reconciled tip!)
    expect(await gitSetup.local.isAncestor(gitTipBeforeSync, s3.gitSha!)).toBe(true);

    // Both line 1, line 2 (from git) AND line 20 (from nv) MUST be preserved!
    const finalShared = new TextDecoder().decode((await server.client.readFile(s3.nvId!, "shared.txt"))!);
    expect(finalShared).toContain("line-1-git");
    expect(finalShared).toContain("line-2-git");
    expect(finalShared).toContain("line-20-nv");

    // Byte-for-byte equality between git, remote, and nanoversion
    const gitSnap = await readGitSnapshot(gitSetup.local, s3.gitSha!);
    const remoteSnap = await readGitSnapshot(gitSetup.remote, (await gitSetup.remote.revParseCommit("refs/heads/main"))!);
    const nvSnap = await readNvSnapshot(server.client, s3.nvId!);
    assertSnapshotsEqual(gitSnap, nvSnap, "reconciled local vs nv");
    assertSnapshotsEqual(remoteSnap, nvSnap, "reconciled remote vs nv");

    // Idempotent repeat: zero loops!
    const s4 = await bridge.syncBidirectional({ push: true });
    expect(s4.status).toBe("up-to-date");
    expect(s4.commitsImported).toBe(0);
    expect(s4.commitsExported).toBe(0);
    expect(s4.gitSha).toBe(s3.gitSha);
    expect(s4.nvId).toBe(s3.nvId);
  });

  test("pr-branch divergence strategy leaves main and nv untouched and exports to nv/main", async () => {
    const { server, gitSetup } = await setupEnv();
    const bridge = new GitHubBridge({
      client: server.client,
      git: gitSetup.local,
      branch: "main",
      remote: "origin",
    });

    await commitGitEdits(gitSetup.local, {
      branch: "main",
      message: "init\n",
      edits: { "file.txt": { kind: "file", bytes: textBytes("v1\n") } },
      pushRemote: "origin",
    });
    const initSync = await bridge.syncBidirectional();

    const gitDiverged = await commitGitEdits(gitSetup.local, {
      branch: "main",
      message: "git change\n",
      edits: { "git.txt": { kind: "file", bytes: textBytes("git\n") } },
      pushRemote: "origin",
    });
    const nvDiverged = await server.client.write({
      parent: initSync.nvId!,
      author: "Agent <agent@example.com>",
      message: "nv change\n",
      timeMs: 1_700_000_500_000,
      edits: [{ path: "nv.txt", content: { kind: "file", bytes: textBytes("nv\n") } }],
      land: "main",
    });

    const prRes = await bridge.syncBidirectional({
      strategy: "pr-branch",
      prBranch: "nv/main",
      push: true,
    });
    expect(prRes.status).toBe("pr-branch");
    expect(prRes.prBranch).toBe("nv/main");
    expect(prRes.commitsExported).toBe(1);
    expect(prRes.pushed).toBe(true);

    // Neither main nor nv ref was mutated
    expect(await gitSetup.local.revParseCommit("refs/heads/main")).toBe(gitDiverged);
    expect(await server.client.getRef("main")).toBe(nvDiverged.landed!.changeset);

    // PR branch on remote matches NV tip byte-for-byte
    const prRemoteSha = await gitSetup.remote.revParseCommit("refs/heads/nv/main");
    expect(prRemoteSha).toBe(prRes.prBranchSha!);
    assertSnapshotsEqual(
      await readGitSnapshot(gitSetup.remote, prRemoteSha!),
      await readNvSnapshot(server.client, nvDiverged.landed!.changeset),
      "pr-branch vs nv",
    );
  });

  test("same-line conflict throws BridgeConflictError without mutating nvRef, and supports conflictBranch fallback", async () => {
    const { server, gitSetup } = await setupEnv();
    const bridge = new GitHubBridge({
      client: server.client,
      git: gitSetup.local,
      branch: "main",
      remote: "origin",
    });

    await commitGitEdits(gitSetup.local, {
      branch: "main",
      message: "init\n",
      edits: { "conflict.txt": { kind: "file", bytes: textBytes("same line\n") } },
      pushRemote: "origin",
    });
    const s0 = await bridge.syncBidirectional();

    // Multi-commit git side where commit 1 is clean and commit 2 conflicts -> nvRef must NOT be partially mutated!
    await commitGitEdits(gitSetup.local, {
      branch: "main",
      message: "git clean commit 1\n",
      edits: { "clean.txt": { kind: "file", bytes: textBytes("clean\n") } },
    });
    await commitGitEdits(gitSetup.local, {
      branch: "main",
      message: "git conflicting commit 2\n",
      edits: { "conflict.txt": { kind: "file", bytes: textBytes("git version\n") } },
      pushRemote: "origin",
    });

    const nvWrite = await server.client.write({
      parent: s0.nvId!,
      author: "Agent <agent@example.com>",
      message: "nv conflicting edit\n",
      timeMs: 1_700_000_600_000,
      edits: [{ path: "conflict.txt", content: { kind: "file", bytes: textBytes("nv version\n") } }],
      land: "main",
    });
    const nvBeforeConflict = nvWrite.landed!.changeset;

    let caught: BridgeConflictError | null = null;
    try {
      await bridge.syncBidirectional({ strategy: "nanoversion-rebase" });
    } catch (err) {
      if (err instanceof BridgeConflictError) caught = err;
      else throw err;
    }
    expect(caught).not.toBeNull();
    expect(caught!.paths).toEqual(["conflict.txt"]);
    // Atomic guarantee: commit 1 was NOT partially landed on nvRef!
    expect(await server.client.getRef("main")).toBe(nvBeforeConflict);

    // With conflictBranch set, exports NV tip to conflict branch instead of throwing
    const fallback = await bridge.syncBidirectional({
      strategy: "nanoversion-rebase",
      conflictBranch: "nv/conflict-main",
      push: true,
    });
    expect(fallback.status).toBe("conflict");
    expect(fallback.conflictPaths).toEqual(["conflict.txt"]);
    expect(fallback.conflictBranch).toBe("nv/conflict-main");
    expect(fallback.pushed).toBe(true);
    expect(await server.client.getRef("main")).toBe(nvBeforeConflict);

    const conflictSha = await gitSetup.remote.revParseCommit("refs/heads/nv/conflict-main");
    assertSnapshotsEqual(
      await readGitSnapshot(gitSetup.remote, conflictSha!),
      await readNvSnapshot(server.client, nvBeforeConflict),
      "conflict branch vs nv",
    );

    // Simulate merging the conflict-resolution PR (merge commit with parents [main, nv/conflict-main])
    const gitMainTip = (await gitSetup.local.revParseCommit("refs/heads/main"))!;
    const resolvedTree = await gitSetup.local.mktree([
      { mode: "100644", type: "blob", sha: await gitSetup.local.hashObject(textBytes("clean\n")), name: "clean.txt" },
      { mode: "100644", type: "blob", sha: await gitSetup.local.hashObject(textBytes("resolved manually\n")), name: "conflict.txt" },
    ]);
    const prMergeSha = await gitSetup.local.commitTree({
      treeSha: resolvedTree,
      parents: [gitMainTip, conflictSha!],
      authorName: "Human Reviewer",
      authorEmail: "reviewer@example.com",
      authorDate: "1700000700 +0000",
      message: "Merge pull request #1 from nv/conflict-main\n",
    });
    await gitSetup.local.updateRef("refs/heads/main", prMergeSha, gitMainTip);
    await gitSetup.local.push("origin", "refs/heads/main:refs/heads/main");

    const afterPrMerge = await bridge.syncBidirectional({ strategy: "nanoversion-rebase", push: true });
    expect(afterPrMerge.status).toBe("reconciled");
    expect(afterPrMerge.gitSha).toBe(prMergeSha);
    assertSnapshotsEqual(
      await readGitSnapshot(gitSetup.local, prMergeSha),
      await readNvSnapshot(server.client, afterPrMerge.nvId!),
      "after conflict PR merge",
    );

    // Zero loops after conflict PR merge
    const repeatAfterMerge = await bridge.syncBidirectional({ strategy: "nanoversion-rebase", push: true });
    expect(repeatAfterMerge.status).toBe("up-to-date");
  });

  test("pathFilter, transformMessage, onProgress, and dryRun work cleanly", async () => {
    const { server, gitSetup } = await setupEnv();
    const events: BridgeProgressEvent[] = [];
    const bridge = new GitHubBridge({
      client: server.client,
      git: gitSetup.local,
      branch: "main",
      pathFilter: (path) => !path.startsWith("secrets/"),
      transformMessage: (msg, ctx) => `[${ctx.direction}] ${msg.trim()}\n`,
      onProgress: (ev) => events.push(ev),
    });

    await commitGitEdits(gitSetup.local, {
      branch: "main",
      message: "add public and secret\n",
      edits: {
        "public.txt": { kind: "file", bytes: textBytes("ok\n") },
        "secrets/key.txt": { kind: "file", bytes: textBytes("super-secret\n") },
      },
    });

    // dryRun must not mutate nanoversion
    const dry = await bridge.syncBidirectional({ dryRun: true });
    expect(dry.status).toBe("dry-run");
    expect(dry.commitsImported).toBe(1);
    expect(await server.client.getRef("main")).toBeNull();
    expect((await readWatermark(server.client, bridge.watermarkRef)).state).toBeNull();

    // Real sync filters out secrets/ and transforms commit message
    const real = await bridge.syncBidirectional();
    expect(real.status).toBe("git-to-nv");
    expect(events.length).toBeGreaterThan(0);

    const nvFiles = await server.client.walkTree(real.nvId!);
    expect(nvFiles.map((f) => f.path)).toEqual(["public.txt"]);
    const cs = await server.client.getChangeset(real.nvId!);
    expect(cs.message).toBe("[git-to-nv] add public and secret\n");
  });

  test("CLI git-to-nv, nv-to-git, and sync commands run end-to-end with --json", async () => {
    const { server, gitSetup } = await setupEnv();
    const cliPath = resolve(import.meta.dir, "../src/cli.ts");

    await commitGitEdits(gitSetup.local, {
      branch: "main",
      message: "cli test\n",
      edits: { "hello.txt": { kind: "file", bytes: textBytes("from cli\n") } },
      pushRemote: "origin",
    });

    const r1 = spawnSync(
      "bun",
      [cliPath, "git-to-nv", "--nv-url", server.url, "--git-dir", gitSetup.localDir, "--branch", "main", "--json"],
      { encoding: "utf-8" },
    );
    expect(r1.status).toBe(0);
    const parsed1 = JSON.parse(r1.stdout);
    expect(parsed1.status).toBe("synced");
    expect(parsed1.commitsImported).toBe(1);

    const r2 = spawnSync(
      "bun",
      [cliPath, "sync", "--nv-url", server.url, "--git-dir", gitSetup.localDir, "--branch", "main", "--json"],
      { encoding: "utf-8" },
    );
    expect(r2.status).toBe(0);
    const parsed2 = JSON.parse(r2.stdout);
    expect(parsed2.status).toBe("up-to-date");
  });

  test("openPullRequest creates then idempotently updates PR via GitHub REST API", async () => {
    const requests: Array<{ method: string; url: string; body: unknown }> = [];
    let openPrs: Array<{ number: number; html_url: string }> = [];

    const stub = createServer((req, res) => {
      const chunks: Buffer[] = [];
      req.on("data", (c) => chunks.push(c));
      req.on("end", () => {
        const raw = Buffer.concat(chunks).toString("utf-8");
        const body = raw ? JSON.parse(raw) : null;
        requests.push({ method: req.method!, url: req.url!, body });
        res.setHeader("content-type", "application/json");
        if (req.method === "GET") {
          res.end(JSON.stringify(openPrs));
        } else if (req.method === "POST") {
          openPrs = [{ number: 42, html_url: "https://github.com/acme/demo/pull/42" }];
          res.statusCode = 201;
          res.end(JSON.stringify(openPrs[0]));
        } else if (req.method === "PATCH") {
          res.end(JSON.stringify(openPrs[0]));
        }
      });
    });

    await new Promise<void>((r) => stub.listen(0, "127.0.0.1", () => r()));
    const addr = stub.address();
    const port = typeof addr === "object" && addr ? addr.port : 0;
    const apiUrl = `http://127.0.0.1:${port}`;

    try {
      const created = await openPullRequest({
        repository: "acme/demo",
        token: "test-token",
        head: "nv/main",
        base: "main",
        title: "Sync nanoversion",
        body: "first body",
        apiUrl,
      });
      expect(created).toEqual({
        number: 42,
        url: "https://github.com/acme/demo/pull/42",
        created: true,
      });

      const updated = await openPullRequest({
        repository: "acme/demo",
        token: "test-token",
        head: "nv/main",
        base: "main",
        title: "Sync nanoversion",
        body: "second body",
        apiUrl,
      });
      expect(updated).toEqual({
        number: 42,
        url: "https://github.com/acme/demo/pull/42",
        created: false,
      });
      expect(requests.map((r) => r.method)).toEqual(["GET", "POST", "GET", "PATCH"]);
    } finally {
      await new Promise<void>((r) => stub.close(() => r()));
    }
  });

  test("runFromGitHubActions reads env, exports pr-branch, pushes, and opens PR", async () => {
    const { server, gitSetup } = await setupEnv();
    await commitGitEdits(gitSetup.local, {
      branch: "main",
      message: "init\n",
      edits: { "a.txt": { kind: "file", bytes: textBytes("a\n") } },
      pushRemote: "origin",
    });
    const initBridge = new GitHubBridge({ client: server.client, git: gitSetup.local, branch: "main" });
    const s0 = await initBridge.syncGitToNanoversion();

    // Diverge both sides
    await commitGitEdits(gitSetup.local, {
      branch: "main",
      message: "git edit\n",
      edits: { "g.txt": { kind: "file", bytes: textBytes("g\n") } },
      pushRemote: "origin",
    });
    await server.client.write({
      parent: s0.nvId,
      author: "Agent <agent@example.com>",
      message: "nv edit\n",
      timeMs: 1_700_000_900_000,
      edits: [{ path: "n.txt", content: { kind: "file", bytes: textBytes("n\n") } }],
      land: "main",
    });

    const stub = createServer((req, res) => {
      const chunks: Buffer[] = [];
      req.on("data", (c) => chunks.push(c));
      req.on("end", () => {
        res.setHeader("content-type", "application/json");
        if (req.method === "GET") {
          res.end("[]");
        } else if (req.method === "POST") {
          res.statusCode = 201;
          res.end(JSON.stringify({ number: 7, html_url: "https://github.com/acme/demo/pull/7" }));
        }
      });
    });
    await new Promise<void>((r) => stub.listen(0, "127.0.0.1", () => r()));
    const addr = stub.address();
    const port = typeof addr === "object" && addr ? addr.port : 0;

    try {
      const runRes = await runFromGitHubActions({
        env: {
          GITHUB_REPOSITORY: "acme/demo",
          GITHUB_REF_NAME: "main",
          GITHUB_TOKEN: "gh-token",
          GITHUB_WORKSPACE: gitSetup.localDir,
          GITHUB_API_URL: `http://127.0.0.1:${port}`,
          NV_URL: server.url,
          NV_DIRECTION: "bidirectional",
          NV_STRATEGY: "pr-branch",
          NV_PR_BRANCH: "nv/main",
          NV_PUSH: "true",
          NV_OPEN_PR: "true",
        },
      });
      expect(runRes.sync.status).toBe("pr-branch");
      expect(runRes.pullRequest).toEqual({
        number: 7,
        url: "https://github.com/acme/demo/pull/7",
        created: true,
      });
    } finally {
      await new Promise<void>((r) => stub.close(() => r()));
    }
  });
});

describe("Multi-branch pattern sync (syncBranches)", () => {
  test("matchBranchPattern and isInternalBridgeRef handle globs, special chars, and internal refs", () => {
    expect(matchBranchPattern("main", "main")).toBe(true);
    expect(matchBranchPattern("main-2", "main")).toBe(false);
    expect(matchBranchPattern("agent/alpha", "agent/*")).toBe(true);
    expect(matchBranchPattern("agent/team/alpha", "agent/*")).toBe(false);
    expect(matchBranchPattern("agent/team/alpha", "agent/**")).toBe(true);
    expect(matchBranchPattern("agent/alpha", "agent/**")).toBe(true);
    expect(matchBranchPattern("release/v1.0", "release/v?.?")).toBe(true);
    expect(matchBranchPattern("release/v10.0", "release/v?.?")).toBe(false);
    expect(matchBranchPattern("release/v1.0+rc1", "release/v1.0+rc1")).toBe(true);
    expect(matchBranchPattern("a/b/fix", "**/fix")).toBe(true);
    expect(matchBranchPattern("fix", "**/fix")).toBe(true);
    expect(matchBranchPattern("main", "")).toBe(false);

    expect(isInternalBridgeRef("bridge")).toBe(true);
    expect(isInternalBridgeRef("bridge/git/main")).toBe(true);
    expect(isInternalBridgeRef("nv")).toBe(true);
    expect(isInternalBridgeRef("nv/main")).toBe(true);
    expect(isInternalBridgeRef("nv/conflict-agent/a")).toBe(true);
    expect(isInternalBridgeRef("HEAD")).toBe(true);
    expect(isInternalBridgeRef("main")).toBe(false);
    expect(isInternalBridgeRef("agent/alpha")).toBe(false);
    expect(isInternalBridgeRef("sync-pr/main", ["sync-pr/"])).toBe(true);
  });

  test("discovers matching branches across Git (local + remote-tracking) and Nanoversion while ignoring internal refs", async () => {
    const { server, gitSetup } = await setupEnv();

    // Local Git branches (including ignored & internal refs)
    await commitGitEdits(gitSetup.local, {
      branch: "main",
      message: "main init\n",
      edits: { "main.txt": { kind: "file", bytes: textBytes("main\n") } },
      pushRemote: "origin",
    });
    await commitGitEdits(gitSetup.local, {
      branch: "agent/alpha",
      message: "alpha init\n",
      edits: { "alpha.txt": { kind: "file", bytes: textBytes("alpha\n") } },
      pushRemote: "origin",
    });
    await commitGitEdits(gitSetup.local, {
      branch: "agent/team/nested",
      message: "nested init\n",
      edits: { "nested.txt": { kind: "file", bytes: textBytes("nested\n") } },
      pushRemote: "origin",
    });
    await commitGitEdits(gitSetup.local, {
      branch: "feature/unrelated",
      message: "unrelated\n",
      edits: { "u.txt": { kind: "file", bytes: textBytes("u\n") } },
    });
    await commitGitEdits(gitSetup.local, {
      branch: "nv/main",
      message: "internal nv branch\n",
      edits: { "i.txt": { kind: "file", bytes: textBytes("i\n") } },
    });
    await commitGitEdits(gitSetup.local, {
      branch: "bridge/git/main",
      message: "internal bridge branch\n",
      edits: { "b.txt": { kind: "file", bytes: textBytes("b\n") } },
    });

    // Remote-only branch (like actions/checkout with fetch-depth: 0)
    await commitGitEdits(gitSetup.remote, {
      branch: "agent/remote-only",
      message: "remote only\n",
      edits: { "remote.txt": { kind: "file", bytes: textBytes("remote\n") } },
    });
    await gitSetup.local.fetch("origin");
    expect(await gitSetup.local.revParseCommit("refs/heads/agent/remote-only")).toBeNull();
    expect(await gitSetup.local.revParseCommit("refs/remotes/origin/agent/remote-only")).not.toBeNull();

    // Nanoversion-only branch + ignored + internal NV refs
    await server.client.write({
      parent: null,
      author: "Agent <agent@example.com>",
      message: "nv only\n",
      timeMs: 1_700_001_000_000,
      edits: [{ path: "nv-only.txt", content: { kind: "file", bytes: textBytes("nv only\n") } }],
      land: "agent/nv-only",
    });
    await server.client.write({
      parent: null,
      author: "Agent <agent@example.com>",
      message: "ignored nv\n",
      timeMs: 1_700_001_000_000,
      edits: [{ path: "x.txt", content: { kind: "file", bytes: textBytes("x\n") } }],
      land: "other/ignored",
    });
    const wmBlob = await server.client.putBlob(textBytes("{}"));
    await server.client.compareAndSwap("bridge/git/main", null, wmBlob);
    await server.client.compareAndSwap("nv/internal", null, wmBlob);

    const discoveredBidi = await discoverBranches({
      client: server.client,
      git: gitSetup.local,
      remote: "origin",
      patterns: ["main", "agent/*"],
      direction: "bidirectional",
    });
    expect(discoveredBidi).toEqual(["agent/alpha", "agent/nv-only", "agent/remote-only", "main"]);

    const discoveredGitOnly = await discoverBranches({
      client: server.client,
      git: gitSetup.local,
      remote: "origin",
      patterns: ["main", "agent/**"],
      direction: "git-to-nv",
    });
    expect(discoveredGitOnly).toEqual(["agent/alpha", "agent/remote-only", "agent/team/nested", "main"]);

    const discoveredNvOnly = await discoverBranches({
      client: server.client,
      git: gitSetup.local,
      patterns: ["**"],
      direction: "nv-to-git",
    });
    expect(discoveredNvOnly).toEqual(["agent/nv-only", "other/ignored"]);

    // Dry run must NOT hydrate remote-only local branch or mutate NV
    const dry = await syncBranches({
      client: server.client,
      git: gitSetup.local,
      remote: "origin",
      patterns: ["main", "agent/*"],
      direction: "bidirectional",
      dryRun: true,
    });
    expect(dry.status).toBe("dry-run");
    expect(dry.summary.total).toBe(4);
    expect(dry.summary.dryRun).toBe(4);
    expect(await gitSetup.local.revParseCommit("refs/heads/agent/remote-only")).toBeNull();
    expect(await server.client.getRef("main")).toBeNull();

    // Real bidirectional sync across all 4 discovered branches
    const res = await syncBranches({
      client: server.client,
      git: gitSetup.local,
      remote: "origin",
      patterns: ["main", "agent/*"],
      direction: "bidirectional",
      push: true,
    });
    expect(res.status).toBe("synced");
    expect(res.summary).toEqual({
      total: 4,
      synced: 4,
      upToDate: 0,
      prBranches: 0,
      conflicts: 0,
      dryRun: 0,
    });
    expect(res.branches.map((b) => [b.branch, b.status])).toEqual([
      ["agent/alpha", "git-to-nv"],
      ["agent/nv-only", "nv-to-git"],
      ["agent/remote-only", "git-to-nv"],
      ["main", "git-to-nv"],
    ]);

    // Verify snapshots match byte-for-byte on all 4 branches (including bare remote for nv-only)
    for (const entry of res.branches) {
      const localSha = (await gitSetup.local.revParseCommit(`refs/heads/${entry.branch}`))!;
      const remoteSha = (await gitSetup.remote.revParseCommit(`refs/heads/${entry.branch}`))!;
      const nvId = (await server.client.getRef(entry.branch))!;
      const nvSnap = await readNvSnapshot(server.client, nvId);
      assertSnapshotsEqual(await readGitSnapshot(gitSetup.local, localSha), nvSnap, `local ${entry.branch}`);
      assertSnapshotsEqual(await readGitSnapshot(gitSetup.remote, remoteSha), nvSnap, `remote ${entry.branch}`);
    }

    // Repeat is idempotent up-to-date
    const repeat = await syncBranches({
      client: server.client,
      git: gitSetup.local,
      remote: "origin",
      patterns: ["main", "agent/*"],
      direction: "bidirectional",
      push: true,
    });
    expect(repeat.status).toBe("up-to-date");
    expect(repeat.summary.upToDate).toBe(4);
    expect(repeat.summary.synced).toBe(0);
  });

  test("isolates per-branch conflicts so healthy branches finish syncing (with and without conflictBranchPrefix)", async () => {
    const { server, gitSetup } = await setupEnv();
    const baseShared = "line1\nline2\nline3\nline4\nline5\n";

    // Seed 3 branches and sync them initially
    await commitGitEdits(gitSetup.local, {
      branch: "main",
      message: "init main\n",
      edits: { "main.txt": { kind: "file", bytes: textBytes("v1\n") } },
      pushRemote: "origin",
    });
    await commitGitEdits(gitSetup.local, {
      branch: "agent/clean",
      message: "init clean\n",
      edits: { "shared.txt": { kind: "file", bytes: textBytes(baseShared) } },
      pushRemote: "origin",
    });
    await commitGitEdits(gitSetup.local, {
      branch: "agent/conflict",
      message: "init conflict\n",
      edits: { "shared.txt": { kind: "file", bytes: textBytes(baseShared) } },
      pushRemote: "origin",
    });

    const init = await syncBranches({
      client: server.client,
      git: gitSetup.local,
      remote: "origin",
      patterns: ["main", "agent/*"],
      push: true,
    });
    expect(init.status).toBe("synced");

    const cleanNv0 = (await server.client.getRef("agent/clean"))!;
    const conflictNv0 = (await server.client.getRef("agent/conflict"))!;

    // 1. main advances on Git only
    await commitGitEdits(gitSetup.local, {
      branch: "main",
      message: "main v2\n",
      edits: { "main.txt": { kind: "file", bytes: textBytes("v2\n") } },
      pushRemote: "origin",
    });

    // 2. agent/clean diverges on disjoint lines -> should reconcile cleanly!
    await commitGitEdits(gitSetup.local, {
      branch: "agent/clean",
      message: "git edits line1\n",
      edits: { "shared.txt": { kind: "file", bytes: textBytes("line1-git\nline2\nline3\nline4\nline5\n") } },
      pushRemote: "origin",
    });
    await server.client.write({
      parent: cleanNv0,
      author: "Agent <agent@example.com>",
      message: "nv edits line5\n",
      timeMs: 1_700_002_000_000,
      edits: [{ path: "shared.txt", content: { kind: "file", bytes: textBytes("line1\nline2\nline3\nline4\nline5-nv\n") } }],
      land: "agent/clean",
    });

    // 3. agent/conflict diverges on SAME line -> true conflict!
    await commitGitEdits(gitSetup.local, {
      branch: "agent/conflict",
      message: "git edits line2\n",
      edits: { "shared.txt": { kind: "file", bytes: textBytes("line1\nline2-git\nline3\nline4\nline5\n") } },
      pushRemote: "origin",
    });
    const conflictNvWrite = await server.client.write({
      parent: conflictNv0,
      author: "Agent <agent@example.com>",
      message: "nv edits line2\n",
      timeMs: 1_700_002_100_000,
      edits: [{ path: "shared.txt", content: { kind: "file", bytes: textBytes("line1\nline2-nv\nline3\nline4\nline5\n") } }],
      land: "agent/conflict",
    });
    const conflictNvTip = conflictNvWrite.landed!.changeset;

    // Without conflictBranchPrefix: conflict is isolated, other branches still sync!
    const isolated = await syncBranches({
      client: server.client,
      git: gitSetup.local,
      remote: "origin",
      patterns: ["main", "agent/*"],
      strategy: "nanoversion-rebase",
      push: true,
    });
    expect(isolated.status).toBe("partial-conflict");
    expect(isolated.summary).toEqual({
      total: 3,
      synced: 2,
      upToDate: 0,
      prBranches: 0,
      conflicts: 1,
      dryRun: 0,
    });

    const byBranch = new Map(isolated.branches.map((b) => [b.branch, b]));
    expect(byBranch.get("agent/clean")!.status).toBe("reconciled");
    expect(byBranch.get("main")!.status).toBe("git-to-nv");
    expect(byBranch.get("agent/conflict")!.status).toBe("conflict");
    expect(byBranch.get("agent/conflict")!.conflictPaths).toEqual(["shared.txt"]);
    expect(byBranch.get("agent/conflict")!.error).toContain("shared.txt");

    // Atomic guarantee on conflicted branch + full reconciliation on clean branch
    expect(await server.client.getRef("agent/conflict")).toBe(conflictNvTip);
    const cleanText = new TextDecoder().decode(
      (await server.client.readFile((await server.client.getRef("agent/clean"))!, "shared.txt"))!,
    );
    expect(cleanText).toContain("line1-git");
    expect(cleanText).toContain("line5-nv");

    // With conflictBranchPrefix: exports NV tip for conflicted branch to nv/conflict-agent/conflict
    const withFallback = await syncBranches({
      client: server.client,
      git: gitSetup.local,
      remote: "origin",
      patterns: ["main", "agent/*"],
      strategy: "nanoversion-rebase",
      conflictBranchPrefix: "nv/conflict-",
      push: true,
    });
    expect(withFallback.status).toBe("partial-conflict");
    expect(withFallback.summary).toEqual({
      total: 3,
      synced: 0,
      upToDate: 2,
      prBranches: 0,
      conflicts: 1,
      dryRun: 0,
    });
    const fallbackEntry = withFallback.branches.find((b) => b.branch === "agent/conflict")!;
    expect(fallbackEntry.conflictBranch).toBe("nv/conflict-agent/conflict");
    expect(fallbackEntry.pushed).toBe(true);
    const remoteConflictSha = await gitSetup.remote.revParseCommit("refs/heads/nv/conflict-agent/conflict");
    expect(remoteConflictSha).toBe(fallbackEntry.conflictBranchSha!);
    assertSnapshotsEqual(
      await readGitSnapshot(gitSetup.remote, remoteConflictSha!),
      await readNvSnapshot(server.client, conflictNvTip),
      "multi-branch conflict fallback",
    );
  });

  test("exports per-branch PR branches for bidirectional and nv-to-git strategies", async () => {
    const { server, gitSetup } = await setupEnv();

    for (const branch of ["main", "agent/one", "agent/two"]) {
      await commitGitEdits(gitSetup.local, {
        branch,
        message: `init ${branch}\n`,
        edits: { "base.txt": { kind: "file", bytes: textBytes(`${branch}\n`) } },
        pushRemote: "origin",
      });
    }
    await syncBranches({
      client: server.client,
      git: gitSetup.local,
      remote: "origin",
      patterns: ["main", "agent/*"],
      push: true,
    });

    const mainNv0 = (await server.client.getRef("main"))!;
    const oneNv0 = (await server.client.getRef("agent/one"))!;

    // Diverge main and agent/one; leave agent/two unchanged
    const mainGitDiverged = await commitGitEdits(gitSetup.local, {
      branch: "main",
      message: "git main edit\n",
      edits: { "git.txt": { kind: "file", bytes: textBytes("g\n") } },
      pushRemote: "origin",
    });
    const mainNvDiverged = await server.client.write({
      parent: mainNv0,
      author: "Agent <agent@example.com>",
      message: "nv main edit\n",
      timeMs: 1_700_003_000_000,
      edits: [{ path: "nv-main.txt", content: { kind: "file", bytes: textBytes("nm\n") } }],
      land: "main",
    });

    const oneGitDiverged = await commitGitEdits(gitSetup.local, {
      branch: "agent/one",
      message: "git one edit\n",
      edits: { "git-one.txt": { kind: "file", bytes: textBytes("go\n") } },
      pushRemote: "origin",
    });
    const oneNvDiverged = await server.client.write({
      parent: oneNv0,
      author: "Agent <agent@example.com>",
      message: "nv one edit\n",
      timeMs: 1_700_003_100_000,
      edits: [{ path: "nv-one.txt", content: { kind: "file", bytes: textBytes("no\n") } }],
      land: "agent/one",
    });

    const prBidi = await syncBranches({
      client: server.client,
      git: gitSetup.local,
      remote: "origin",
      patterns: ["main", "agent/*"],
      direction: "bidirectional",
      strategy: "pr-branch",
      push: true,
    });
    expect(prBidi.status).toBe("pr-branch");
    expect(prBidi.summary).toEqual({
      total: 3,
      synced: 0,
      upToDate: 1,
      prBranches: 2,
      conflicts: 0,
      dryRun: 0,
    });

    // Base branches remain untouched
    expect(await gitSetup.local.revParseCommit("refs/heads/main")).toBe(mainGitDiverged);
    expect(await gitSetup.local.revParseCommit("refs/heads/agent/one")).toBe(oneGitDiverged);

    // PR branches match NV tips on remote
    const nvMainPrSha = await gitSetup.remote.revParseCommit("refs/heads/nv/main");
    const nvOnePrSha = await gitSetup.remote.revParseCommit("refs/heads/nv/agent/one");
    assertSnapshotsEqual(
      await readGitSnapshot(gitSetup.remote, nvMainPrSha!),
      await readNvSnapshot(server.client, mainNvDiverged.landed!.changeset),
      "pr-branch nv/main",
    );
    assertSnapshotsEqual(
      await readGitSnapshot(gitSetup.remote, nvOnePrSha!),
      await readNvSnapshot(server.client, oneNvDiverged.landed!.changeset),
      "pr-branch nv/agent/one",
    );

    // Also verify nv-to-git with strategy=pr-branch exports NV-ahead branch even when Git didn't move
    const twoNv0 = (await server.client.getRef("agent/two"))!;
    const twoNv1 = await server.client.write({
      parent: twoNv0,
      author: "Agent <agent@example.com>",
      message: "nv two edit\n",
      timeMs: 1_700_003_200_000,
      edits: [{ path: "nv-two.txt", content: { kind: "file", bytes: textBytes("nt\n") } }],
      land: "agent/two",
    });

    const prNvToGit = await syncBranches({
      client: server.client,
      git: gitSetup.local,
      remote: "origin",
      patterns: ["agent/two"],
      direction: "nv-to-git",
      strategy: "pr-branch",
      push: true,
    });
    expect(prNvToGit.status).toBe("pr-branch");
    expect(prNvToGit.branches[0]!.prBranch).toBe("nv/agent/two");
    const nvTwoPrSha = await gitSetup.remote.revParseCommit("refs/heads/nv/agent/two");
    assertSnapshotsEqual(
      await readGitSnapshot(gitSetup.remote, nvTwoPrSha!),
      await readNvSnapshot(server.client, twoNv1.landed!.changeset),
      "nv-to-git pr-branch nv/agent/two",
    );
  });

  test("CLI sync-branches runs end-to-end with --patterns, --strategy pr-branch, --open-pr, and --fail-on-conflict", async () => {
    const { server, gitSetup } = await setupEnv();
    const cliPath = resolve(import.meta.dir, "../src/cli.ts");

    for (const branch of ["main", "agent/cli"]) {
      await commitGitEdits(gitSetup.local, {
        branch,
        message: `init ${branch}\n`,
        edits: { "f.txt": { kind: "file", bytes: textBytes("base\n") } },
        pushRemote: "origin",
      });
    }

    // Initial sync via CLI
    const r0 = spawnSync(
      "bun",
      [
        cliPath,
        "sync-branches",
        "--nv-url",
        server.url,
        "--git-dir",
        gitSetup.localDir,
        "--patterns",
        "main,agent/*",
        "--push",
        "--json",
      ],
      { encoding: "utf-8" },
    );
    expect(r0.status).toBe(0);
    const p0 = JSON.parse(r0.stdout);
    expect(p0.status).toBe("synced");
    expect(p0.summary.total).toBe(2);
    expect(p0.summary.synced).toBe(2);

    // Diverge agent/cli on both sides (same-line conflict) and test --strategy pr-branch + --open-pr
    const cliNv0 = (await server.client.getRef("agent/cli"))!;
    await commitGitEdits(gitSetup.local, {
      branch: "agent/cli",
      message: "git edit\n",
      edits: { "f.txt": { kind: "file", bytes: textBytes("git-line\n") } },
      pushRemote: "origin",
    });
    await server.client.write({
      parent: cliNv0,
      author: "Agent <agent@example.com>",
      message: "nv edit\n",
      timeMs: 1_700_004_000_000,
      edits: [{ path: "f.txt", content: { kind: "file", bytes: textBytes("nv-line\n") } }],
      land: "agent/cli",
    });

    const openedPrs: Array<{ head: string; base: string }> = [];
    const stub = createServer((req, res) => {
      const chunks: Buffer[] = [];
      req.on("data", (c) => chunks.push(c));
      req.on("end", () => {
        res.setHeader("content-type", "application/json");
        if (req.method === "GET") {
          res.end("[]");
        } else if (req.method === "POST") {
          const body = JSON.parse(Buffer.concat(chunks).toString("utf-8")) as { head: string; base: string };
          openedPrs.push({ head: body.head, base: body.base });
          res.statusCode = 201;
          res.end(JSON.stringify({ number: 11, html_url: "https://github.com/acme/demo/pull/11" }));
        }
      });
    });
    await new Promise<void>((r) => stub.listen(0, "127.0.0.1", () => r()));
    const addr = stub.address();
    const port = typeof addr === "object" && addr ? addr.port : 0;

    const runCliAsync = (args: string[], env: Record<string, string | undefined>) =>
      new Promise<{ status: number | null; stdout: string; stderr: string }>((resolveRun, rejectRun) => {
        const child = spawn("bun", args, { env, stdio: ["ignore", "pipe", "pipe"] });
        let stdout = "";
        let stderr = "";
        child.stdout.on("data", (chunk: Buffer) => {
          stdout += chunk.toString("utf-8");
        });
        child.stderr.on("data", (chunk: Buffer) => {
          stderr += chunk.toString("utf-8");
        });
        child.on("error", rejectRun);
        child.on("close", (code) => resolveRun({ status: code, stdout, stderr }));
      });

    try {
      const rPr = await runCliAsync(
        [
          cliPath,
          "sync-branches",
          "--nv-url",
          server.url,
          "--git-dir",
          gitSetup.localDir,
          "--patterns",
          "main,agent/*",
          "--strategy",
          "pr-branch",
          "--push",
          "--open-pr",
          "--json",
        ],
        {
          ...process.env,
          GITHUB_REPOSITORY: "acme/demo",
          GITHUB_TOKEN: "test-token",
          GITHUB_API_URL: `http://127.0.0.1:${port}`,
        },
      );
      expect(rPr.status).toBe(0);
      const pPr = JSON.parse(rPr.stdout);
      expect(pPr.status).toBe("pr-branch");
      expect(pPr.summary.prBranches).toBe(1);
      expect(pPr.summary.upToDate).toBe(1);
      expect(openedPrs).toEqual([{ head: "nv/agent/cli", base: "agent/cli" }]);
      const cliEntry = pPr.branches.find((b: { branch: string }) => b.branch === "agent/cli");
      expect(cliEntry.pullRequest.number).toBe(11);

      // With nanoversion-rebase and --fail-on-conflict, prints JSON summary and exits with code 2
      const rConflict = spawnSync(
        "bun",
        [
          cliPath,
          "sync-branches",
          "--nv-url",
          server.url,
          "--git-dir",
          gitSetup.localDir,
          "--patterns",
          "main,agent/*",
          "--strategy",
          "nanoversion-rebase",
          "--fail-on-conflict",
          "--json",
        ],
        { encoding: "utf-8" },
      );
      expect(rConflict.status).toBe(2);
      const pConflict = JSON.parse(rConflict.stdout);
      expect(pConflict.status).toBe("partial-conflict");
      expect(pConflict.summary.conflicts).toBe(1);
      expect(pConflict.summary.upToDate).toBe(1);
    } finally {
      await new Promise<void>((r) => stub.close(() => r()));
    }
  });
});
