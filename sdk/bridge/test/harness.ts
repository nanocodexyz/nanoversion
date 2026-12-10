import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { NanoversionClient } from "../src/client.ts";
import { type FileKind, type HashHex, compareUtf8Paths } from "../src/codec.ts";
import { type GitMktreeEntry, GitRepo, fileKindToGitMode } from "../src/git.ts";

export const NV_SERVER_BIN = resolve(import.meta.dir, "../../../target/release/nv-server");

const textEncoder = new TextEncoder();

export async function findFreePort(): Promise<number> {
  return new Promise((resolvePort, reject) => {
    const server = createServer();
    server.unref();
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      if (!addr || typeof addr === "string") {
        server.close();
        reject(new Error("failed to allocate free port"));
        return;
      }
      const { port } = addr;
      server.close((err) => (err ? reject(err) : resolvePort(port)));
    });
  });
}

export interface RunningNvServer {
  url: string;
  port: number;
  client: NanoversionClient;
  process: ChildProcess;
  stop: () => Promise<void>;
}

export async function startNvServer(): Promise<RunningNvServer> {
  const port = await findFreePort();
  const url = `http://127.0.0.1:${port}`;
  const child = spawn(
    NV_SERVER_BIN,
    ["serve", "--listen", `127.0.0.1:${port}`, "--store", "memory", "--event-loops", "1", "--workers", "4"],
    { stdio: ["ignore", "pipe", "pipe"] },
  );

  let stderr = "";
  child.stderr.on("data", (chunk: Buffer) => {
    stderr += chunk.toString("utf-8");
  });

  const client = new NanoversionClient({ url, timeoutMs: 5000 });
  const deadline = Date.now() + 5000;
  let healthy = false;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) {
      throw new Error(`nv-server exited early (code ${child.exitCode}): ${stderr}`);
    }
    try {
      if (await client.health()) {
        healthy = true;
        break;
      }
    } catch {
      // retry until listening
    }
    await new Promise((r) => setTimeout(r, 15));
  }

  if (!healthy) {
    child.kill("SIGKILL");
    throw new Error(`nv-server failed to become healthy within 5s: ${stderr}`);
  }

  const stop = async (): Promise<void> => {
    if (child.exitCode !== null) return;
    await new Promise<void>((done) => {
      const timer = setTimeout(() => {
        child.kill("SIGKILL");
        done();
      }, 2000);
      child.once("exit", () => {
        clearTimeout(timer);
        done();
      });
      child.kill("SIGTERM");
    });
  };

  return { url, port, client, process: child, stop };
}

export interface TempGitSetup {
  rootDir: string;
  bareRemoteDir: string;
  localDir: string;
  remote: GitRepo;
  local: GitRepo;
  cleanup: () => void;
}

function gitSync(cwd: string, args: string[]): string {
  const res = spawnSync("git", args, { cwd, encoding: "utf-8" });
  if (res.status !== 0) {
    throw new Error(`git ${args.join(" ")} failed: ${res.stderr}`);
  }
  return res.stdout.trim();
}

export function createTempGitSetup(opts?: { bareLocal?: boolean }): TempGitSetup {
  const rootDir = mkdtempSync(join(tmpdir(), "nv-bridge-test-"));
  const bareRemoteDir = join(rootDir, "remote.git");
  const localDir = join(rootDir, opts?.bareLocal ? "local.git" : "local");

  gitSync(rootDir, ["init", "--bare", "-b", "main", bareRemoteDir]);
  if (opts?.bareLocal) {
    gitSync(rootDir, ["init", "--bare", "-b", "main", localDir]);
  } else {
    gitSync(rootDir, ["init", "-b", "main", localDir]);
  }
  gitSync(localDir, ["remote", "add", "origin", bareRemoteDir]);

  return {
    rootDir,
    bareRemoteDir,
    localDir,
    remote: new GitRepo(bareRemoteDir),
    local: new GitRepo(localDir),
    cleanup: () => rmSync(rootDir, { recursive: true, force: true }),
  };
}

export interface FileEntrySpec {
  kind: FileKind;
  bytes: Uint8Array;
}

export function textBytes(text: string): Uint8Array {
  return textEncoder.encode(text);
}

interface DirNode {
  dirs: Map<string, DirNode>;
  files: Map<string, { kind: FileKind; sha: string }>;
}

async function buildGitTreeFromSpec(
  git: GitRepo,
  files: Map<string, FileEntrySpec>,
): Promise<string> {
  const rootNode: DirNode = { dirs: new Map(), files: new Map() };
  const sortedPaths = Array.from(files.keys()).sort(compareUtf8Paths);

  for (const path of sortedPaths) {
    const spec = files.get(path)!;
    const sha = await git.hashObject(spec.bytes);
    const parts = path.split("/");
    let node = rootNode;
    for (let i = 0; i < parts.length - 1; i++) {
      const seg = parts[i]!;
      let child = node.dirs.get(seg);
      if (!child) {
        child = { dirs: new Map(), files: new Map() };
        node.dirs.set(seg, child);
      }
      node = child;
    }
    node.files.set(parts[parts.length - 1]!, { kind: spec.kind, sha });
  }

  const writeNode = async (node: DirNode): Promise<string> => {
    const entries: GitMktreeEntry[] = [];
    for (const [name, child] of node.dirs) {
      const childSha = await writeNode(child);
      entries.push({ mode: "040000", type: "tree", sha: childSha, name });
    }
    for (const [name, file] of node.files) {
      entries.push({
        mode: fileKindToGitMode(file.kind),
        type: "blob",
        sha: file.sha,
        name,
      });
    }
    return git.mktree(entries);
  };

  return writeNode(rootNode);
}

export async function readGitSnapshot(
  git: GitRepo,
  rev: string,
): Promise<Map<string, FileEntrySpec>> {
  const entries = await git.lsTree(rev);
  const blobs = await git.catFileBatch(entries.map((e) => e.sha));
  const map = new Map<string, FileEntrySpec>();
  for (const entry of entries) {
    map.set(entry.path, { kind: entry.kind, bytes: blobs.get(entry.sha)! });
  }
  return map;
}

export async function readNvSnapshot(
  client: NanoversionClient,
  rev: HashHex,
): Promise<Map<string, FileEntrySpec>> {
  const entries = await client.walkTree(rev);
  const uniqueHashes = Array.from(new Set(entries.map((e) => e.blob)));
  const fetched = await client.getObjects(uniqueHashes.map((hash) => ({ namespace: "blob" as const, hash })));
  const blobMap = new Map<HashHex, Uint8Array>();
  for (let i = 0; i < uniqueHashes.length; i++) {
    blobMap.set(uniqueHashes[i]!, fetched[i]!);
  }
  const map = new Map<string, FileEntrySpec>();
  for (const entry of entries) {
    map.set(entry.path, { kind: entry.kind, bytes: blobMap.get(entry.blob)! });
  }
  return map;
}

export async function commitGitEdits(
  git: GitRepo,
  opts: {
    branch: string;
    edits: Record<string, FileEntrySpec | null>;
    authorName?: string;
    authorEmail?: string;
    timeSec?: number;
    message: string;
    pushRemote?: string;
  },
): Promise<string> {
  const fullRef = opts.branch.startsWith("refs/") ? opts.branch : `refs/heads/${opts.branch}`;
  const parent = await git.revParseCommit(fullRef);
  const files = parent ? await readGitSnapshot(git, parent) : new Map<string, FileEntrySpec>();

  for (const [path, value] of Object.entries(opts.edits)) {
    if (value === null) {
      files.delete(path);
    } else {
      files.set(path, value);
    }
  }

  const treeSha = await buildGitTreeFromSpec(git, files);
  const date = `${opts.timeSec ?? 1_700_000_000} +0000`;
  const commitSha = await git.commitTree({
    treeSha,
    parents: parent ? [parent] : [],
    authorName: opts.authorName ?? "Alice Dev",
    authorEmail: opts.authorEmail ?? "alice@example.com",
    authorDate: date,
    message: opts.message,
  });
  await git.updateRef(fullRef, commitSha);
  if (opts.pushRemote) {
    await git.push(opts.pushRemote, `${fullRef}:${fullRef}`);
  }
  return commitSha;
}

export function assertSnapshotsEqual(
  gitSnap: Map<string, FileEntrySpec>,
  nvSnap: Map<string, FileEntrySpec>,
  context = "",
): void {
  const gitPaths = Array.from(gitSnap.keys()).sort(compareUtf8Paths);
  const nvPaths = Array.from(nvSnap.keys()).sort(compareUtf8Paths);
  const prefix = context ? `[${context}] ` : "";

  if (gitPaths.length !== nvPaths.length) {
    throw new Error(
      `${prefix}path count mismatch: git=${gitPaths.length} (${gitPaths.join(",")}) vs nv=${nvPaths.length} (${nvPaths.join(",")})`,
    );
  }
  for (let i = 0; i < gitPaths.length; i++) {
    const path = gitPaths[i]!;
    if (path !== nvPaths[i]) {
      throw new Error(`${prefix}path mismatch at index ${i}: git=${path} vs nv=${nvPaths[i]}`);
    }
    const g = gitSnap.get(path)!;
    const n = nvSnap.get(path)!;
    if (g.kind !== n.kind) {
      throw new Error(`${prefix}kind mismatch for ${path}: git=${g.kind} vs nv=${n.kind}`);
    }
    if (g.bytes.length !== n.bytes.length) {
      throw new Error(`${prefix}byte length mismatch for ${path}: git=${g.bytes.length} vs nv=${n.bytes.length}`);
    }
    for (let b = 0; b < g.bytes.length; b++) {
      if (g.bytes[b] !== n.bytes[b]) {
        throw new Error(`${prefix}byte mismatch for ${path} at offset ${b}: git=${g.bytes[b]} vs nv=${n.bytes[b]}`);
      }
    }
  }
}
