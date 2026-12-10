import {
  AlreadyPresentError,
  ConflictError,
  NanoversionClient,
  NanoversionError,
} from "./client.ts";
import {
  type Changeset,
  type FileKind,
  type HashHex,
  type TreeEntry,
  type WriteEdit,
  compareUtf8Paths,
  decodeTree,
} from "./codec.ts";
import {
  type GitCommitMeta,
  type GitMktreeEntry,
  GitRepo,
  fileKindToGitMode,
} from "./git.ts";

export const WATERMARK_VERSION = 1;
export const COMMIT_MAP_ENTRIES_MAX = 256;
const CAS_RETRY_MAX = 8;

export type ImportMode = "commits" | "snapshot";
export type DivergenceStrategy = "nanoversion-rebase" | "pr-branch";
export type SyncDirection = "git-to-nv" | "nv-to-git" | "bidirectional";

export interface BridgeWatermark {
  version: 1;
  branch: string;
  nvRef: string;
  gitSha: string;
  nvId: HashHex;
  commitMap: Record<string, HashHex>;
  nvToGit: Record<HashHex, string>;
  updatedAtMs: number;
}

export interface MessageTransformContext {
  direction: "git-to-nv" | "nv-to-git";
  branch: string;
  nvRef: string;
  gitSha?: string;
  nvId?: HashHex;
  author: string;
}

export interface BridgeProgressEvent {
  phase:
    | "inspect"
    | "import-commit"
    | "rebase"
    | "export-commit"
    | "reconcile"
    | "push"
    | "watermark"
    | "done";
  message: string;
  current?: number;
  total?: number;
  gitSha?: string;
  nvId?: HashHex;
}

export interface CommonBridgeOptions {
  client: NanoversionClient;
  git: GitRepo;
  branch: string;
  gitRef?: string;
  nvRef?: string;
  watermarkRef?: string;
  pathFilter?: (path: string) => boolean;
  transformMessage?: (message: string, ctx: MessageTransformContext) => string;
  onProgress?: (event: BridgeProgressEvent) => void;
  dryRun?: boolean;
}

export interface SyncGitToNanoversionOptions extends CommonBridgeOptions {
  mode?: ImportMode;
  updateWatermark?: boolean;
}

export interface SyncNanoversionToGitOptions extends CommonBridgeOptions {
  targetBranch?: string;
  remote?: string;
  push?: boolean;
  forcePush?: boolean;
  updateWatermark?: boolean;
}

export interface SyncBidirectionalOptions extends CommonBridgeOptions {
  mode?: ImportMode;
  strategy?: DivergenceStrategy;
  prBranch?: string;
  conflictBranch?: string;
  remote?: string;
  push?: boolean;
}

export interface GitToNvResult {
  direction: "git-to-nv";
  status: "up-to-date" | "synced" | "dry-run";
  branch: string;
  nvRef: string;
  gitSha: string;
  nvId: HashHex;
  commitsImported: number;
  rebased: boolean;
  dryRun: boolean;
  importedMap: Record<string, HashHex>;
}

export interface NvToGitResult {
  direction: "nv-to-git";
  status: "up-to-date" | "synced" | "dry-run";
  branch: string;
  targetBranch: string;
  nvRef: string;
  gitSha: string | null;
  nvId: HashHex | null;
  commitsExported: number;
  pushed: boolean;
  dryRun: boolean;
  exportedMap: Record<HashHex, string>;
}

export interface BidirectionalSyncResult {
  direction: "bidirectional";
  status: "up-to-date" | "git-to-nv" | "nv-to-git" | "reconciled" | "pr-branch" | "conflict" | "dry-run";
  branch: string;
  nvRef: string;
  gitSha: string | null;
  nvId: HashHex | null;
  commitsImported: number;
  commitsExported: number;
  rebased: boolean;
  pushed: boolean;
  dryRun: boolean;
  prBranch?: string;
  prBranchSha?: string;
  conflictBranch?: string;
  conflictBranchSha?: string;
  conflictPaths?: string[];
}

export class BridgeConflictError extends Error {
  readonly paths: string[];
  readonly branch: string;
  readonly nvRef: string;
  readonly gitSha: string;
  readonly nvId: HashHex;

  constructor(
    paths: string[],
    details: { branch: string; nvRef: string; gitSha: string; nvId: HashHex },
  ) {
    super(
      `bridge conflict between git ${details.branch} (${details.gitSha.slice(0, 12)}) and nanoversion ${details.nvRef} (${details.nvId.slice(0, 12)}) on ${paths.length} path(s): ${paths.join(", ")}`,
    );
    this.name = "BridgeConflictError";
    this.paths = [...paths];
    this.branch = details.branch;
    this.nvRef = details.nvRef;
    this.gitSha = details.gitSha;
    this.nvId = details.nvId;
  }
}

export interface OpenPullRequestOptions {
  repository: string;
  token: string;
  head: string;
  base: string;
  title: string;
  body: string;
  apiUrl?: string;
  fetch?: typeof globalThis.fetch;
}

export interface OpenPullRequestResult {
  number: number;
  url: string;
  created: boolean;
}

export interface GitHubActionsRunOverrides {
  env?: Record<string, string | undefined>;
  client?: NanoversionClient;
  git?: GitRepo;
  pathFilter?: (path: string) => boolean;
  transformMessage?: (message: string, ctx: MessageTransformContext) => string;
  onProgress?: (event: BridgeProgressEvent) => void;
  fetch?: typeof globalThis.fetch;
}

export type BranchSyncStatus =
  | "up-to-date"
  | "synced"
  | "git-to-nv"
  | "nv-to-git"
  | "reconciled"
  | "pr-branch"
  | "conflict"
  | "dry-run";

export interface BranchSyncEntry {
  branch: string;
  nvRef: string;
  direction: SyncDirection;
  status: BranchSyncStatus;
  gitSha: string | null;
  nvId: HashHex | null;
  commitsImported: number;
  commitsExported: number;
  rebased: boolean;
  pushed: boolean;
  dryRun: boolean;
  targetBranch?: string;
  prBranch?: string;
  prBranchSha?: string;
  conflictBranch?: string;
  conflictBranchSha?: string;
  conflictPaths?: string[];
  error?: string;
  pullRequest?: OpenPullRequestResult;
  result?: GitToNvResult | NvToGitResult | BidirectionalSyncResult;
}

export interface SyncBranchesSummary {
  total: number;
  synced: number;
  upToDate: number;
  prBranches: number;
  conflicts: number;
  dryRun: number;
}

export interface SyncBranchesResult {
  direction: SyncDirection;
  strategy: DivergenceStrategy;
  patterns: string[];
  status: "up-to-date" | "synced" | "partial-conflict" | "conflict" | "pr-branch" | "dry-run";
  branches: BranchSyncEntry[];
  summary: SyncBranchesSummary;
  dryRun: boolean;
}

export interface DiscoverBranchesOptions {
  client?: NanoversionClient | string;
  git?: GitRepo | string;
  token?: string;
  patterns: string[];
  direction?: SyncDirection;
  remote?: string;
  includeRemoteBranches?: boolean;
  excludePrefixes?: string[];
}

export interface SyncBranchesOptions {
  client: NanoversionClient | string;
  git: GitRepo | string;
  token?: string;
  patterns: string[];
  direction?: SyncDirection;
  mode?: ImportMode;
  strategy?: DivergenceStrategy;
  prBranchPrefix?: string;
  conflictBranchPrefix?: string;
  remote?: string;
  includeRemoteBranches?: boolean;
  push?: boolean;
  forcePush?: boolean;
  dryRun?: boolean;
  pathFilter?: (path: string) => boolean;
  transformMessage?: (message: string, ctx: MessageTransformContext) => string;
  onProgress?: (event: BridgeProgressEvent) => void;
}

export interface GitHubActionsRunResult {
  sync: GitToNvResult | NvToGitResult | BidirectionalSyncResult;
  pullRequest?: OpenPullRequestResult;
}

const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder("utf-8", { fatal: false });

export function defaultWatermarkRef(branch: string): string {
  const sanitized = branch
    .split("/")
    .filter((part) => part.length > 0 && part !== "." && part !== "..")
    .map((part) => part.replace(/[^A-Za-z0-9._-]/g, "_"))
    .join("/");
  return `bridge/git/${sanitized || "default"}`;
}

function boundRecord<V>(
  existing: Record<string, V>,
  additions: Record<string, V>,
  pinnedKey: string,
  pinnedValue: V,
  maxEntries = COMMIT_MAP_ENTRIES_MAX,
): Record<string, V> {
  const entries = new Map<string, V>();
  for (const [k, v] of Object.entries(existing)) entries.set(k, v);
  for (const [k, v] of Object.entries(additions)) {
    entries.delete(k);
    entries.set(k, v);
  }
  entries.delete(pinnedKey);
  entries.set(pinnedKey, pinnedValue);
  while (entries.size > maxEntries) {
    const oldest = entries.keys().next().value;
    if (oldest === undefined || oldest === pinnedKey) break;
    entries.delete(oldest);
  }
  const out: Record<string, V> = {};
  for (const [k, v] of entries) out[k] = v;
  return out;
}

function parseAuthorIdentity(raw: string): { name: string; email: string } {
  const cleaned = raw.replace(/[\r\n\0]/g, " ").trim();
  const match = cleaned.match(/^([^<>]+?)\s*<([^<>\s]+)>$/);
  if (match) {
    return {
      name: match[1]!.trim() || "nanoversion",
      email: match[2]!.trim(),
    };
  }
  const name = cleaned.replace(/[<>]/g, "").trim() || "nanoversion";
  const local =
    name
      .toLowerCase()
      .replace(/[^a-z0-9._-]+/g, "-")
      .replace(/^-+|-+$/g, "") || "nanoversion";
  return { name, email: `${local}@nanoversion.local` };
}

function formatGitAuthor(commit: GitCommitMeta): string {
  const name = commit.authorName.replace(/[\r\n\0<>]/g, " ").trim() || "git";
  const email = commit.authorEmail.replace(/[\r\n\0<>\s]/g, "").trim() || "git@local";
  return `${name} <${email}>`;
}

function formatGitDateFromMs(timeMs: number): string {
  const sec = Number.isFinite(timeMs) && timeMs > 0 ? Math.floor(timeMs / 1000) : 0;
  return `${sec} +0000`;
}

function sameBytes(a: Uint8Array, b: Uint8Array): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    if (a[i] !== b[i]) return false;
  }
  return true;
}

export async function readWatermark(
  client: NanoversionClient,
  watermarkRef: string,
): Promise<{ hash: HashHex | null; state: BridgeWatermark | null }> {
  const hash = await client.getRef(watermarkRef);
  if (hash === null) return { hash: null, state: null };
  try {
    const raw = await client.getBlob(hash);
    const parsed = JSON.parse(textDecoder.decode(raw)) as Partial<BridgeWatermark>;
    if (
      parsed.version !== WATERMARK_VERSION ||
      typeof parsed.gitSha !== "string" ||
      typeof parsed.nvId !== "string"
    ) {
      return { hash, state: null };
    }
    return {
      hash,
      state: {
        version: WATERMARK_VERSION,
        branch: typeof parsed.branch === "string" ? parsed.branch : "",
        nvRef: typeof parsed.nvRef === "string" ? parsed.nvRef : "",
        gitSha: parsed.gitSha,
        nvId: parsed.nvId,
        commitMap: parsed.commitMap && typeof parsed.commitMap === "object" ? { ...parsed.commitMap } : {},
        nvToGit: parsed.nvToGit && typeof parsed.nvToGit === "object" ? { ...parsed.nvToGit } : {},
        updatedAtMs: typeof parsed.updatedAtMs === "number" ? parsed.updatedAtMs : 0,
      },
    };
  } catch (err) {
    if (err instanceof NanoversionError && err.code === "missing") {
      return { hash, state: null };
    }
    throw err;
  }
}

async function writeWatermarkCas(
  client: NanoversionClient,
  watermarkRef: string,
  update: {
    branch: string;
    nvRef: string;
    gitSha: string;
    nvId: HashHex;
    addCommitMap?: Record<string, HashHex>;
    addNvToGit?: Record<HashHex, string>;
  },
): Promise<BridgeWatermark> {
  for (let attempt = 0; attempt < CAS_RETRY_MAX; attempt++) {
    const current = await readWatermark(client, watermarkRef);
    const nextState: BridgeWatermark = {
      version: WATERMARK_VERSION,
      branch: update.branch,
      nvRef: update.nvRef,
      gitSha: update.gitSha,
      nvId: update.nvId,
      commitMap: boundRecord(
        current.state?.commitMap ?? {},
        update.addCommitMap ?? {},
        update.gitSha,
        update.nvId,
      ),
      nvToGit: boundRecord(
        current.state?.nvToGit ?? {},
        update.addNvToGit ?? {},
        update.nvId,
        update.gitSha,
      ),
      updatedAtMs: Date.now(),
    };
    const payload = textEncoder.encode(JSON.stringify(nextState));
    const blobHash = await client.putBlob(payload);
    if (current.hash === blobHash) {
      return nextState;
    }
    const swapped = await client.compareAndSwap(watermarkRef, current.hash, blobHash);
    if (swapped) {
      return nextState;
    }
  }
  throw new NanoversionError(
    `failed to update bridge watermark ${watermarkRef} after ${CAS_RETRY_MAX} CAS attempts`,
    { code: "contended", status: 429 },
  );
}

type GitFileMap = Map<string, { kind: FileKind; sha: string }>;

interface ExportCaches {
  nvTreeToGit: Map<string, string>;
  nvBlobToGit: Map<HashHex, string>;
  nvTreeEntries: Map<HashHex, TreeEntry[]>;
  pendingBlobBytes: Map<HashHex, Uint8Array>;
  gitCommitFiles: Map<string, GitFileMap>;
  dirKeyToGitTree: Map<string, string>;
}

function createExportCaches(): ExportCaches {
  return {
    nvTreeToGit: new Map(),
    nvBlobToGit: new Map(),
    nvTreeEntries: new Map(),
    pendingBlobBytes: new Map(),
    gitCommitFiles: new Map(),
    dirKeyToGitTree: new Map(),
  };
}

interface BuildDirNode {
  dirs: Map<string, BuildDirNode>;
  files: Map<string, { kind: FileKind; sha: string }>;
}

async function buildGitTreeFromFileMap(
  git: GitRepo,
  files: GitFileMap,
  caches: ExportCaches,
): Promise<string> {
  const rootNode: BuildDirNode = { dirs: new Map(), files: new Map() };
  const sortedPaths = Array.from(files.keys()).sort(compareUtf8Paths);

  for (const path of sortedPaths) {
    const file = files.get(path)!;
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
    node.files.set(parts[parts.length - 1]!, file);
  }

  const writeNode = async (node: BuildDirNode): Promise<string> => {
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
    entries.sort((a, b) => compareUtf8Paths(a.name, b.name));
    const key = entries.map((e) => `${e.mode} ${e.type} ${e.sha} ${e.name}`).join("\0");
    const cached = caches.dirKeyToGitTree.get(key);
    if (cached !== undefined) return cached;
    const treeSha = await git.mktree(entries);
    caches.dirKeyToGitTree.set(key, treeSha);
    return treeSha;
  };

  return writeNode(rootNode);
}

async function loadGitFileMap(
  git: GitRepo,
  commitSha: string,
  caches: ExportCaches,
  pathFilter?: (path: string) => boolean,
): Promise<GitFileMap> {
  const cached = caches.gitCommitFiles.get(commitSha);
  if (cached !== undefined) return new Map(cached);
  const entries = await git.lsTree(commitSha);
  const map: GitFileMap = new Map();
  for (const entry of entries) {
    if (pathFilter && !pathFilter(entry.path)) continue;
    map.set(entry.path, { kind: entry.kind, sha: entry.sha });
  }
  caches.gitCommitFiles.set(commitSha, new Map(map));
  return map;
}

async function materializeChangesetGitTree(
  client: NanoversionClient,
  git: GitRepo,
  cs: Changeset,
  firstParentGitSha: string | null,
  caches: ExportCaches,
  pathFilter?: (path: string) => boolean,
): Promise<{ treeSha: string; fileMap: GitFileMap }> {
  if (cs.parents.length > 0 && firstParentGitSha === null) {
    const rootTreeHash = await client.getRootTree(cs.id);
    const treeSha = await exportNvTreeToGit(client, git, cs.id, rootTreeHash, caches, pathFilter);
    const entries = await git.lsTree(treeSha);
    const fileMap: GitFileMap = new Map();
    for (const entry of entries) {
      fileMap.set(entry.path, { kind: entry.kind, sha: entry.sha });
    }
    return { treeSha, fileMap };
  }

  const fileMap: GitFileMap =
    firstParentGitSha !== null
      ? await loadGitFileMap(git, firstParentGitSha, caches, pathFilter)
      : new Map();

  const missingBlobs: HashHex[] = [];
  const seenBlobs = new Set<HashHex>();
  for (const change of cs.changes) {
    if (pathFilter && !pathFilter(change.path)) continue;
    if (change.op === "put" && !caches.nvBlobToGit.has(change.blob) && !seenBlobs.has(change.blob)) {
      seenBlobs.add(change.blob);
      missingBlobs.push(change.blob);
    }
  }

  if (missingBlobs.length > 0) {
    const fetched = await client.getObjects(missingBlobs.map((hash) => ({ namespace: "blob" as const, hash })));
    for (let i = 0; i < missingBlobs.length; i++) {
      const hash = missingBlobs[i]!;
      const raw = fetched[i];
      if (raw === null || raw === undefined) {
        throw new NanoversionError(`missing blob object ${hash}`, { code: "missing", status: 404 });
      }
      caches.nvBlobToGit.set(hash, await git.hashObject(raw));
    }
  }

  for (const change of cs.changes) {
    if (pathFilter && !pathFilter(change.path)) continue;
    if (change.op === "delete") {
      fileMap.delete(change.path);
    } else {
      const gitBlobSha = caches.nvBlobToGit.get(change.blob);
      if (!gitBlobSha) {
        throw new Error(`internal error: missing hashed git blob for ${change.blob}`);
      }
      fileMap.set(change.path, { kind: change.kind, sha: gitBlobSha });
    }
  }

  const treeSha = await buildGitTreeFromFileMap(git, fileMap, caches);
  return { treeSha, fileMap };
}

async function prefetchNvSubtree(
  client: NanoversionClient,
  changesetId: HashHex,
  rootTreeHash: HashHex,
  caches: ExportCaches,
  pathFilter?: (path: string) => boolean,
): Promise<void> {
  let treeFrontier: Array<{ prefix: string; hash: HashHex }> = [{ prefix: "", hash: rootTreeHash }];
  const missingBlobs = new Set<HashHex>();

  while (treeFrontier.length > 0) {
    const toFetchTrees: HashHex[] = [];
    const seen = new Set<HashHex>();
    for (const node of treeFrontier) {
      const cacheKey = pathFilter ? `${node.prefix}:${node.hash}` : node.hash;
      if (caches.nvTreeToGit.has(cacheKey)) continue;
      if (!caches.nvTreeEntries.has(node.hash) && !seen.has(node.hash)) {
        seen.add(node.hash);
        toFetchTrees.push(node.hash);
      }
    }

    if (toFetchTrees.length > 0) {
      let remaining = toFetchTrees;
      for (let attempt = 0; attempt < 4 && remaining.length > 0; attempt++) {
        if (attempt > 0) {
          await new Promise((r) => setTimeout(r, 15 * attempt));
          await client.getRootTree(changesetId);
        }
        const fetched = await client.getObjects(remaining.map((hash) => ({ namespace: "tree" as const, hash })));
        const stillMissing: HashHex[] = [];
        for (let i = 0; i < remaining.length; i++) {
          const raw = fetched[i];
          const hash = remaining[i]!;
          if (raw === null || raw === undefined) {
            stillMissing.push(hash);
          } else {
            caches.nvTreeEntries.set(hash, decodeTree(raw));
          }
        }
        remaining = stillMissing;
      }
      if (remaining.length > 0) {
        throw new NanoversionError(`missing tree object ${remaining[0]!}`, { code: "missing", status: 404 });
      }
    }

    const nextFrontier: Array<{ prefix: string; hash: HashHex }> = [];
    for (const node of treeFrontier) {
      const cacheKey = pathFilter ? `${node.prefix}:${node.hash}` : node.hash;
      if (caches.nvTreeToGit.has(cacheKey)) continue;
      const entries = caches.nvTreeEntries.get(node.hash)!;
      for (const entry of entries) {
        const fullPath = node.prefix ? `${node.prefix}/${entry.name}` : entry.name;
        if (entry.kind === "dir") {
          nextFrontier.push({ prefix: fullPath, hash: entry.hash });
        } else {
          if (pathFilter && !pathFilter(fullPath)) continue;
          if (!caches.nvBlobToGit.has(entry.hash)) {
            missingBlobs.add(entry.hash);
          }
        }
      }
    }
    treeFrontier = nextFrontier;
  }

  if (missingBlobs.size > 0) {
    const blobHashes = Array.from(missingBlobs);
    const fetched = await client.getObjects(blobHashes.map((hash) => ({ namespace: "blob" as const, hash })));
    for (let i = 0; i < blobHashes.length; i++) {
      const hash = blobHashes[i]!;
      const raw = fetched[i];
      if (raw === null || raw === undefined) {
        throw new NanoversionError(`missing blob object ${hash}`, { code: "missing", status: 404 });
      }
      caches.nvBlobToGit.set(hash, "");
      caches.pendingBlobBytes.set(hash, raw);
    }
  }
}

async function exportNvTreeToGit(
  client: NanoversionClient,
  git: GitRepo,
  changesetId: HashHex,
  rootTreeHash: HashHex,
  caches: ExportCaches,
  pathFilter?: (path: string) => boolean,
): Promise<string> {
  await prefetchNvSubtree(client, changesetId, rootTreeHash, caches, pathFilter);

  for (const [nvHash, gitSha] of caches.nvBlobToGit) {
    if (gitSha === "") {
      const bytes = caches.pendingBlobBytes.get(nvHash);
      caches.pendingBlobBytes.delete(nvHash);
      if (bytes === undefined) {
        const direct = await client.getBlob(nvHash);
        caches.nvBlobToGit.set(nvHash, await git.hashObject(direct));
      } else {
        caches.nvBlobToGit.set(nvHash, await git.hashObject(bytes));
      }
    }
  }

  const buildNode = async (prefix: string, treeHash: HashHex): Promise<string | null> => {
    const cacheKey = pathFilter ? `${prefix}:${treeHash}` : treeHash;
    const cached = caches.nvTreeToGit.get(cacheKey);
    if (cached !== undefined) return cached;

    const entries = caches.nvTreeEntries.get(treeHash)!;
    const mktreeEntries: GitMktreeEntry[] = [];

    for (const entry of entries) {
      const fullPath = prefix ? `${prefix}/${entry.name}` : entry.name;
      if (entry.kind === "dir") {
        const childSha = await buildNode(fullPath, entry.hash);
        if (childSha !== null) {
          mktreeEntries.push({
            mode: "040000",
            type: "tree",
            sha: childSha,
            name: entry.name,
          });
        }
      } else {
        if (pathFilter && !pathFilter(fullPath)) continue;
        const blobSha = caches.nvBlobToGit.get(entry.hash);
        if (!blobSha) {
          throw new Error(`internal error: missing hashed git blob for ${entry.hash}`);
        }
        mktreeEntries.push({
          mode: fileKindToGitMode(entry.kind),
          type: "blob",
          sha: blobSha,
          name: entry.name,
        });
      }
    }

    if (mktreeEntries.length === 0 && prefix !== "") {
      return null;
    }

    const gitTreeSha = await git.mktree(mktreeEntries);
    caches.nvTreeToGit.set(cacheKey, gitTreeSha);
    return gitTreeSha;
  };

  const rootSha = await buildNode("", rootTreeHash);
  return rootSha ?? (await git.mktree([]));
}

async function computeSnapshotEdits(
  client: NanoversionClient,
  git: GitRepo,
  nvBaseId: HashHex | null,
  gitSha: string,
  pathFilter?: (path: string) => boolean,
): Promise<WriteEdit[]> {
  const gitFiles = (await git.lsTree(gitSha)).filter((f) => !pathFilter || pathFilter(f.path));
  const gitByPath = new Map(gitFiles.map((f) => [f.path, f]));
  const gitBlobs = await git.catFileBatch(gitFiles.map((f) => f.sha));

  if (nvBaseId === null) {
    return gitFiles
      .sort((a, b) => compareUtf8Paths(a.path, b.path))
      .map((file) => ({
        path: file.path,
        content: { kind: file.kind, bytes: gitBlobs.get(file.sha)! },
      }));
  }

  const nvFiles = (await client.walkTree(nvBaseId)).filter((f) => !pathFilter || pathFilter(f.path));
  const nvByPath = new Map(nvFiles.map((f) => [f.path, f]));

  const blobsToCompare: HashHex[] = [];
  for (const [path, nvFile] of nvByPath) {
    const gitFile = gitByPath.get(path);
    if (gitFile && gitFile.kind === nvFile.kind) {
      blobsToCompare.push(nvFile.blob);
    }
  }
  const nvBlobBytes = new Map<HashHex, Uint8Array>();
  if (blobsToCompare.length > 0) {
    const unique = Array.from(new Set(blobsToCompare));
    const fetched = await client.getObjects(unique.map((hash) => ({ namespace: "blob" as const, hash })));
    for (let i = 0; i < unique.length; i++) {
      const raw = fetched[i];
      if (raw !== null && raw !== undefined) nvBlobBytes.set(unique[i]!, raw);
    }
  }

  const edits: WriteEdit[] = [];
  for (const [path, gitFile] of gitByPath) {
    const bytes = gitBlobs.get(gitFile.sha)!;
    const nvFile = nvByPath.get(path);
    if (nvFile && nvFile.kind === gitFile.kind) {
      const existing = nvBlobBytes.get(nvFile.blob);
      if (existing && sameBytes(existing, bytes)) continue;
    }
    edits.push({ path, content: { kind: gitFile.kind, bytes } });
  }

  for (const path of nvByPath.keys()) {
    if (!gitByPath.has(path)) {
      edits.push({ path, content: null });
    }
  }

  edits.sort((a, b) => compareUtf8Paths(a.path, b.path));
  return edits;
}

async function treesEqual(
  client: NanoversionClient,
  git: GitRepo,
  nvId: HashHex,
  gitSha: string,
  pathFilter?: (path: string) => boolean,
): Promise<boolean> {
  const edits = await computeSnapshotEdits(client, git, nvId, gitSha, pathFilter);
  return edits.length === 0;
}

interface PreparedCommit {
  gitSha: string;
  author: string;
  message: string;
  timeMs: number;
  edits: WriteEdit[];
}

async function landRawChain(
  client: NanoversionClient,
  nvRef: string,
  rawIds: HashHex[],
  branch: string,
  gitSha: string,
  onProgress?: (event: BridgeProgressEvent) => void,
): Promise<{ finalNvId: HashHex; rebased: boolean; landedIds: HashHex[] }> {
  if (rawIds.length === 0) {
    throw new Error("cannot land empty changeset chain");
  }

  for (let attempt = 0; attempt < CAS_RETRY_MAX; attempt++) {
    const head = await client.getRef(nvRef);
    const firstCs = await client.getChangeset(rawIds[0]!);
    const firstParent = firstCs.parents[0] ?? null;

    if (head === firstParent) {
      const landedIds: HashHex[] = [];
      let currentHead = head;
      let raced = false;
      for (const rawId of rawIds) {
        const outcome = await client.land(nvRef, rawId);
        landedIds.push(outcome.changeset);
        if (outcome.rebased) {
          raced = true;
        }
        currentHead = outcome.changeset;
      }
      return {
        finalNvId: currentHead!,
        rebased: raced,
        landedIds,
      };
    }

    if (head === null) {
      const outcome = await client.land(nvRef, rawIds[rawIds.length - 1]!);
      return {
        finalNvId: outcome.changeset,
        rebased: outcome.rebased,
        landedIds: rawIds,
      };
    }

    onProgress?.({
      phase: "rebase",
      message: `Rebasing ${rawIds.length} commit(s) onto ${nvRef}@${head.slice(0, 12)}`,
      nvId: head,
      gitSha,
    });

    const rebasedChain: HashHex[] = [];
    let onto: HashHex = head;
    for (const rawId of rawIds) {
      try {
        const rebasedId = await client.rebase(rawId, onto);
        rebasedChain.push(rebasedId);
        onto = rebasedId;
      } catch (err) {
        if (err instanceof AlreadyPresentError) {
          rebasedChain.push(err.onto);
          onto = err.onto;
        } else if (err instanceof ConflictError) {
          throw new BridgeConflictError(err.paths, {
            branch,
            nvRef,
            gitSha,
            nvId: head,
          });
        } else {
          throw err;
        }
      }
    }

    if (onto === head) {
      return { finalNvId: head, rebased: true, landedIds: rebasedChain };
    }

    const toLand = rebasedChain.filter((id, idx) => {
      const prev = idx === 0 ? head : rebasedChain[idx - 1]!;
      return id !== prev;
    });

    if (toLand.length === 0) {
      return { finalNvId: head, rebased: true, landedIds: rebasedChain };
    }

    const headNow = await client.getRef(nvRef);
    if (headNow !== head) {
      continue;
    }

    let finalId: HashHex = head;
    const finalLanded: HashHex[] = [];
    let idxLand = 0;
    for (let i = 0; i < rebasedChain.length; i++) {
      const prev = i === 0 ? head : rebasedChain[i - 1]!;
      const id = rebasedChain[i]!;
      if (id === prev) {
        finalLanded.push(finalId);
        continue;
      }
      const nextToLand = toLand[idxLand++]!;
      try {
        const outcome = await client.land(nvRef, nextToLand);
        finalId = outcome.changeset;
        finalLanded.push(finalId);
      } catch (err) {
        if (err instanceof AlreadyPresentError) {
          finalId = err.onto;
          finalLanded.push(finalId);
        } else if (err instanceof ConflictError) {
          throw new BridgeConflictError(err.paths, {
            branch,
            nvRef,
            gitSha,
            nvId: head,
          });
        } else {
          throw err;
        }
      }
    }

    return { finalNvId: finalId, rebased: true, landedIds: finalLanded };
  }

  throw new NanoversionError(`land contended on ${nvRef} after ${CAS_RETRY_MAX} attempts`, {
    code: "contended",
    status: 429,
  });
}

export async function syncGitToNanoversion(
  opts: SyncGitToNanoversionOptions,
): Promise<GitToNvResult> {
  const { client, git, branch } = opts;
  const nvRef = opts.nvRef ?? branch;
  const watermarkRef = opts.watermarkRef ?? defaultWatermarkRef(branch);
  const mode: ImportMode = opts.mode ?? "commits";
  const dryRun = opts.dryRun ?? false;
  const shouldUpdateWatermark = opts.updateWatermark ?? true;

  opts.onProgress?.({ phase: "inspect", message: `Inspecting git ${branch} and nanoversion ${nvRef}` });

  const gitFullRef = opts.gitRef ?? (branch.startsWith("refs/") ? branch : `refs/heads/${branch}`);
  const gitTip = await git.revParseCommit(gitFullRef);
  if (gitTip === null) {
    throw new Error(`git branch not found: ${branch}`);
  }

  const [nvTip, wmRead] = await Promise.all([
    client.getRef(nvRef),
    readWatermark(client, watermarkRef),
  ]);
  const wm = wmRead.state;

  if (wm !== null && nvTip !== null) {
    if (
      (wm.gitSha === gitTip && wm.nvId === nvTip) ||
      wm.commitMap[gitTip] === nvTip
    ) {
      return {
        direction: "git-to-nv",
        status: "up-to-date",
        branch,
        nvRef,
        gitSha: gitTip,
        nvId: nvTip,
        commitsImported: 0,
        rebased: false,
        dryRun,
        importedMap: {},
      };
    }
  }

  let fromGitSha: string | null = null;
  let baseNvId: HashHex | null = null;
  let forceSnapshot = mode === "snapshot";

  if (wm !== null) {
    if (await git.isAncestor(wm.gitSha, gitTip)) {
      fromGitSha = wm.gitSha;
      baseNvId = wm.nvId;
    } else {
      const common = await git.mergeBase(wm.gitSha, gitTip);
      if (common && wm.commitMap[common]) {
        fromGitSha = common;
        baseNvId = wm.commitMap[common]!;
      } else {
        forceSnapshot = true;
        baseNvId = nvTip ?? wm.nvId;
      }
    }
  } else if (nvTip !== null) {
    forceSnapshot = true;
    baseNvId = nvTip;
  }

  if (fromGitSha === gitTip && baseNvId !== null) {
    return {
      direction: "git-to-nv",
      status: "up-to-date",
      branch,
      nvRef,
      gitSha: gitTip,
      nvId: nvTip ?? baseNvId,
      commitsImported: 0,
      rebased: false,
      dryRun,
      importedMap: {},
    };
  }

  const prepared: PreparedCommit[] = [];
  const skippedGitShas: string[] = [];
  let mergedCurrentNvTip = false;

  if (!forceSnapshot && nvTip !== null && fromGitSha !== null) {
    const spine = await git.logRange(fromGitSha, gitTip, { firstParent: true });
    for (const commit of spine) {
      if (commit.parents.length >= 2) {
        for (let p = 1; p < commit.parents.length; p++) {
          if (await treesEqual(client, git, nvTip, commit.parents[p]!, opts.pathFilter)) {
            mergedCurrentNvTip = true;
            break;
          }
        }
      }
      if (mergedCurrentNvTip) break;
    }
    if (mergedCurrentNvTip) {
      forceSnapshot = true;
      fromGitSha = null;
      baseNvId = nvTip;
    }
  }

  if (forceSnapshot) {
    const tipMeta = await git.readCommit(gitTip);
    let edits: WriteEdit[];
    if (fromGitSha !== null) {
      const diffEntries = (await git.diffTree(fromGitSha, gitTip)).filter(
        (entry) => !opts.pathFilter || opts.pathFilter(entry.path),
      );
      const putShas = diffEntries
        .filter((e): e is Extract<typeof e, { op: "put" }> => e.op === "put")
        .map((e) => e.sha);
      const blobs = await git.catFileBatch(putShas);
      edits = diffEntries
        .map<WriteEdit>((entry) =>
          entry.op === "delete"
            ? { path: entry.path, content: null }
            : { path: entry.path, content: { kind: entry.kind, bytes: blobs.get(entry.sha)! } },
        )
        .sort((a, b) => compareUtf8Paths(a.path, b.path));
    } else {
      edits = await computeSnapshotEdits(client, git, baseNvId, gitTip, opts.pathFilter);
    }

    if (edits.length > 0 || baseNvId === null) {
      const author = formatGitAuthor(tipMeta);
      const message = opts.transformMessage
        ? opts.transformMessage(tipMeta.message, {
            direction: "git-to-nv",
            branch,
            nvRef,
            gitSha: gitTip,
            author,
          })
        : tipMeta.message;
      prepared.push({
        gitSha: gitTip,
        author,
        message,
        timeMs: tipMeta.authorTimeSec * 1000,
        edits,
      });
    } else {
      skippedGitShas.push(gitTip);
    }
  } else {
    const commits = await git.logRange(fromGitSha, gitTip, { firstParent: true });
    let prevSha = fromGitSha;
    for (let i = 0; i < commits.length; i++) {
      const commit = commits[i]!;
      const rawDiff = await git.diffTree(prevSha, commit.sha);
      prevSha = commit.sha;
      const filteredDiff = opts.pathFilter
        ? rawDiff.filter((entry) => opts.pathFilter!(entry.path))
        : rawDiff;

      if (filteredDiff.length === 0 && (baseNvId !== null || prepared.length > 0)) {
        skippedGitShas.push(commit.sha);
        continue;
      }

      const putShas = filteredDiff
        .filter((e): e is Extract<typeof e, { op: "put" }> => e.op === "put")
        .map((e) => e.sha);
      const blobs = await git.catFileBatch(putShas);
      const edits: WriteEdit[] = filteredDiff
        .map<WriteEdit>((entry) =>
          entry.op === "delete"
            ? { path: entry.path, content: null }
            : { path: entry.path, content: { kind: entry.kind, bytes: blobs.get(entry.sha)! } },
        )
        .sort((a, b) => compareUtf8Paths(a.path, b.path));

      const author = formatGitAuthor(commit);
      const message = opts.transformMessage
        ? opts.transformMessage(commit.message, {
            direction: "git-to-nv",
            branch,
            nvRef,
            gitSha: commit.sha,
            author,
          })
        : commit.message;

      prepared.push({
        gitSha: commit.sha,
        author,
        message,
        timeMs: commit.authorTimeSec * 1000,
        edits,
      });
    }
  }

  if (prepared.length === 0) {
    const finalNvId = nvTip ?? baseNvId;
    if (finalNvId === null) {
      throw new Error(`no commits found to import from ${branch}`);
    }
    if (!dryRun && shouldUpdateWatermark) {
      const extraMap: Record<string, HashHex> = {};
      for (const sha of skippedGitShas) extraMap[sha] = finalNvId;
      extraMap[gitTip] = finalNvId;
      await writeWatermarkCas(client, watermarkRef, {
        branch,
        nvRef,
        gitSha: gitTip,
        nvId: finalNvId,
        addCommitMap: extraMap,
        addNvToGit: { [finalNvId]: gitTip },
      });
    }
    return {
      direction: "git-to-nv",
      status: dryRun ? "dry-run" : "up-to-date",
      branch,
      nvRef,
      gitSha: gitTip,
      nvId: finalNvId,
      commitsImported: 0,
      rebased: false,
      dryRun,
      importedMap: { [gitTip]: finalNvId },
    };
  }

  if (dryRun) {
    return {
      direction: "git-to-nv",
      status: "dry-run",
      branch,
      nvRef,
      gitSha: gitTip,
      nvId: nvTip ?? baseNvId ?? "0".repeat(64),
      commitsImported: prepared.length,
      rebased: nvTip !== null && nvTip !== baseNvId,
      dryRun: true,
      importedMap: {},
    };
  }

  const importedMap: Record<string, HashHex> = {};
  const reverseMap: Record<HashHex, string> = {};
  let finalNvId: HashHex;
  let rebased = false;

  if (prepared.length === 1 && nvTip === baseNvId) {
    const single = prepared[0]!;
    opts.onProgress?.({
      phase: "import-commit",
      message: `Importing ${single.gitSha.slice(0, 12)} into ${nvRef}`,
      current: 1,
      total: 1,
      gitSha: single.gitSha,
    });
    try {
      const resp = await client.write({
        parent: baseNvId,
        author: single.author,
        message: single.message,
        timeMs: single.timeMs,
        edits: single.edits,
        land: nvRef,
      });
      finalNvId = resp.landed ? resp.landed.changeset : resp.changeset;
      rebased = resp.landed?.rebased ?? false;
    } catch (err) {
      if (err instanceof AlreadyPresentError) {
        finalNvId = err.onto;
        rebased = true;
      } else if (err instanceof ConflictError) {
        const currentHead = (await client.getRef(nvRef)) ?? baseNvId ?? "0".repeat(64);
        throw new BridgeConflictError(err.paths, {
          branch,
          nvRef,
          gitSha: gitTip,
          nvId: currentHead,
        });
      } else {
        throw err;
      }
    }
    importedMap[single.gitSha] = finalNvId;
    reverseMap[finalNvId] = single.gitSha;
  } else {
    const rawIds: HashHex[] = [];
    let parentId: HashHex | null = baseNvId;
    for (let i = 0; i < prepared.length; i++) {
      const item = prepared[i]!;
      opts.onProgress?.({
        phase: "import-commit",
        message: `Staging commit ${i + 1}/${prepared.length}: ${item.gitSha.slice(0, 12)}`,
        current: i + 1,
        total: prepared.length,
        gitSha: item.gitSha,
      });
      const resp = await client.write({
        parent: parentId,
        author: item.author,
        message: item.message,
        timeMs: item.timeMs,
        edits: item.edits,
        land: null,
      });
      rawIds.push(resp.changeset);
      parentId = resp.changeset;
    }

    try {
      const landed = await landRawChain(client, nvRef, rawIds, branch, gitTip, opts.onProgress);
      finalNvId = landed.finalNvId;
      rebased = landed.rebased;
      for (let i = 0; i < prepared.length; i++) {
        const gSha = prepared[i]!.gitSha;
        const nId = landed.landedIds[i]!;
        importedMap[gSha] = nId;
        reverseMap[nId] = gSha;
      }
    } catch (err) {
      if (!(err instanceof BridgeConflictError) || prepared.length <= 1 || fromGitSha === null) {
        throw err;
      }
      // An intermediate commit conflicted, but a later commit in the range may have resolved it.
      // Attempt 3-way rebase of the net diff (fromGitSha -> gitTip) against baseNvId; true
      // unresolved conflicts still raise BridgeConflictError without touching nvRef.
      const netDiff = (await git.diffTree(fromGitSha, gitTip)).filter(
        (entry) => !opts.pathFilter || opts.pathFilter(entry.path),
      );
      const putShas = netDiff
        .filter((e): e is Extract<typeof e, { op: "put" }> => e.op === "put")
        .map((e) => e.sha);
      const netBlobs = await git.catFileBatch(putShas);
      const netEdits: WriteEdit[] = netDiff
        .map<WriteEdit>((entry) =>
          entry.op === "delete"
            ? { path: entry.path, content: null }
            : { path: entry.path, content: { kind: entry.kind, bytes: netBlobs.get(entry.sha)! } },
        )
        .sort((a, b) => compareUtf8Paths(a.path, b.path));
      const tipItem = prepared[prepared.length - 1]!;
      const squashed = await client.write({
        parent: baseNvId,
        author: tipItem.author,
        message: tipItem.message,
        timeMs: tipItem.timeMs,
        edits: netEdits,
        land: null,
      });
      const landed = await landRawChain(client, nvRef, [squashed.changeset], branch, gitTip, opts.onProgress);
      finalNvId = landed.finalNvId;
      rebased = landed.rebased;
      importedMap[gitTip] = finalNvId;
      reverseMap[finalNvId] = gitTip;
    }
  }

  for (const sha of skippedGitShas) {
    importedMap[sha] = finalNvId;
  }
  importedMap[gitTip] = finalNvId;

  if (shouldUpdateWatermark) {
    opts.onProgress?.({
      phase: "watermark",
      message: `Updating watermark ${watermarkRef}`,
      gitSha: gitTip,
      nvId: finalNvId,
    });
    await writeWatermarkCas(client, watermarkRef, {
      branch,
      nvRef,
      gitSha: gitTip,
      nvId: finalNvId,
      addCommitMap: importedMap,
      addNvToGit: reverseMap,
    });
  }

  opts.onProgress?.({
    phase: "done",
    message: `Imported ${prepared.length} commit(s) to ${nvRef}@${finalNvId.slice(0, 12)}`,
    gitSha: gitTip,
    nvId: finalNvId,
  });

  return {
    direction: "git-to-nv",
    status: "synced",
    branch,
    nvRef,
    gitSha: gitTip,
    nvId: finalNvId,
    commitsImported: prepared.length,
    rebased,
    dryRun: false,
    importedMap,
  };
}

async function collectChangesetsToExport(
  client: NanoversionClient,
  git: GitRepo,
  nvTip: HashHex,
  knownNvToGit: Map<HashHex, string>,
): Promise<Changeset[]> {
  const verifiedKnown = new Map<HashHex, string>();
  for (const [nvId, gitSha] of knownNvToGit) {
    if ((await git.revParseCommit(gitSha)) !== null) {
      verifiedKnown.set(nvId, gitSha);
    }
  }
  knownNvToGit.clear();
  for (const [nvId, gitSha] of verifiedKnown) knownNvToGit.set(nvId, gitSha);

  if (knownNvToGit.has(nvTip)) {
    return [];
  }

  const loaded = new Map<HashHex, Changeset>();
  const stack: HashHex[] = [nvTip];

  while (stack.length > 0) {
    const id = stack.pop()!;
    if (knownNvToGit.has(id) || loaded.has(id)) continue;
    const cs = await client.getChangeset(id);
    loaded.set(id, cs);
    for (const parent of cs.parents) {
      if (!knownNvToGit.has(parent) && !loaded.has(parent)) {
        stack.push(parent);
      }
    }
  }

  const ordered: Changeset[] = [];
  const visited = new Set<HashHex>();
  const visit = (id: HashHex): void => {
    if (visited.has(id)) return;
    const cs = loaded.get(id);
    if (!cs) return;
    visited.add(id);
    for (const parent of cs.parents) {
      visit(parent);
    }
    ordered.push(cs);
  };
  visit(nvTip);
  return ordered;
}

export async function syncNanoversionToGit(
  opts: SyncNanoversionToGitOptions,
): Promise<NvToGitResult> {
  const { client, git, branch } = opts;
  const nvRef = opts.nvRef ?? branch;
  const targetBranch = opts.targetBranch ?? branch;
  const watermarkRef = opts.watermarkRef ?? defaultWatermarkRef(branch);
  const dryRun = opts.dryRun ?? false;
  const shouldUpdateWatermark = opts.updateWatermark ?? targetBranch === branch;

  opts.onProgress?.({
    phase: "inspect",
    message: `Inspecting nanoversion ${nvRef} -> git ${targetBranch}`,
  });

  const targetFullRef = targetBranch.startsWith("refs/") ? targetBranch : `refs/heads/${targetBranch}`;
  const sourceFullRef = opts.gitRef ?? (branch.startsWith("refs/") ? branch : `refs/heads/${branch}`);

  const [nvTip, targetGitTip, sourceGitTip, wmRead] = await Promise.all([
    client.getRef(nvRef),
    git.revParseCommit(targetFullRef),
    git.revParseCommit(sourceFullRef),
    readWatermark(client, watermarkRef),
  ]);
  const wm = wmRead.state;

  if (nvTip === null) {
    return {
      direction: "nv-to-git",
      status: "up-to-date",
      branch,
      targetBranch,
      nvRef,
      gitSha: targetGitTip,
      nvId: null,
      commitsExported: 0,
      pushed: false,
      dryRun,
      exportedMap: {},
    };
  }

  if (
    targetBranch === branch &&
    wm !== null &&
    wm.nvId === nvTip &&
    targetGitTip !== null &&
    wm.gitSha === targetGitTip
  ) {
    return {
      direction: "nv-to-git",
      status: "up-to-date",
      branch,
      targetBranch,
      nvRef,
      gitSha: targetGitTip,
      nvId: nvTip,
      commitsExported: 0,
      pushed: false,
      dryRun,
      exportedMap: {},
    };
  }

  const knownNvToGit = new Map<HashHex, string>();
  if (wm !== null) {
    for (const [k, v] of Object.entries(wm.nvToGit)) knownNvToGit.set(k, v);
    knownNvToGit.set(wm.nvId, wm.gitSha);
  }

  const toExport = await collectChangesetsToExport(client, git, nvTip, knownNvToGit);

  if (toExport.length === 0) {
    const existingGitSha = knownNvToGit.get(nvTip) ?? targetGitTip;
    if (existingGitSha && existingGitSha !== targetGitTip && !dryRun) {
      await git.updateRef(targetFullRef, existingGitSha);
      if (opts.push && opts.remote) {
        await git.push(opts.remote, `${targetFullRef}:${targetFullRef}`, {
          force: opts.forcePush,
        });
      }
    }
    return {
      direction: "nv-to-git",
      status: dryRun ? "dry-run" : "up-to-date",
      branch,
      targetBranch,
      nvRef,
      gitSha: existingGitSha,
      nvId: nvTip,
      commitsExported: 0,
      pushed: Boolean(!dryRun && existingGitSha && existingGitSha !== targetGitTip && opts.push && opts.remote),
      dryRun,
      exportedMap: {},
    };
  }

  if (dryRun) {
    return {
      direction: "nv-to-git",
      status: "dry-run",
      branch,
      targetBranch,
      nvRef,
      gitSha: targetGitTip,
      nvId: nvTip,
      commitsExported: toExport.length,
      pushed: false,
      dryRun: true,
      exportedMap: {},
    };
  }

  const caches = createExportCaches();
  const exportedMap: Record<HashHex, string> = {};
  const reverseMap: Record<string, HashHex> = {};
  let attachedRoot = false;

  for (let i = 0; i < toExport.length; i++) {
    const cs = toExport[i]!;
    opts.onProgress?.({
      phase: "export-commit",
      message: `Exporting changeset ${i + 1}/${toExport.length}: ${cs.id.slice(0, 12)}`,
      current: i + 1,
      total: toExport.length,
      nvId: cs.id,
    });

    const firstParentGit = cs.parents.length > 0 ? (knownNvToGit.get(cs.parents[0]!) ?? null) : null;
    const { treeSha: gitTreeSha, fileMap } = await materializeChangesetGitTree(
      client,
      git,
      cs,
      firstParentGit,
      caches,
      opts.pathFilter,
    );

    const parents: string[] = [];
    for (const parentId of cs.parents) {
      const mapped = knownNvToGit.get(parentId);
      if (mapped && !parents.includes(mapped)) {
        parents.push(mapped);
      }
    }
    if (parents.length === 0 && !attachedRoot && sourceGitTip !== null && wm === null) {
      parents.push(sourceGitTip);
      attachedRoot = true;
    }

    const identity = parseAuthorIdentity(cs.author);
    const gitDate = formatGitDateFromMs(cs.timeMs);
    const message = opts.transformMessage
      ? opts.transformMessage(cs.message, {
          direction: "nv-to-git",
          branch,
          nvRef,
          nvId: cs.id,
          author: cs.author,
        })
      : cs.message;

    const commitSha = await git.commitTree({
      treeSha: gitTreeSha,
      parents,
      authorName: identity.name,
      authorEmail: identity.email,
      authorDate: gitDate,
      committerName: identity.name,
      committerEmail: identity.email,
      committerDate: gitDate,
      message,
    });

    caches.gitCommitFiles.set(commitSha, fileMap);
    knownNvToGit.set(cs.id, commitSha);
    exportedMap[cs.id] = commitSha;
    reverseMap[commitSha] = cs.id;
  }

  const finalGitSha = knownNvToGit.get(nvTip)!;
  await git.updateRef(targetFullRef, finalGitSha);

  let pushed = false;
  if (opts.push && opts.remote) {
    opts.onProgress?.({
      phase: "push",
      message: `Pushing ${targetBranch} to ${opts.remote}`,
      gitSha: finalGitSha,
      nvId: nvTip,
    });
    await git.push(opts.remote, `${targetFullRef}:${targetFullRef}`, {
      force: opts.forcePush,
    });
    pushed = true;
  }

  if (shouldUpdateWatermark) {
    opts.onProgress?.({
      phase: "watermark",
      message: `Updating watermark ${watermarkRef}`,
      gitSha: finalGitSha,
      nvId: nvTip,
    });
    await writeWatermarkCas(client, watermarkRef, {
      branch,
      nvRef,
      gitSha: finalGitSha,
      nvId: nvTip,
      addCommitMap: reverseMap,
      addNvToGit: exportedMap,
    });
  }

  opts.onProgress?.({
    phase: "done",
    message: `Exported ${toExport.length} changeset(s) to ${targetBranch}@${finalGitSha.slice(0, 12)}`,
    gitSha: finalGitSha,
    nvId: nvTip,
  });

  return {
    direction: "nv-to-git",
    status: "synced",
    branch,
    targetBranch,
    nvRef,
    gitSha: finalGitSha,
    nvId: nvTip,
    commitsExported: toExport.length,
    pushed,
    dryRun: false,
    exportedMap,
  };
}

export async function syncBidirectional(
  opts: SyncBidirectionalOptions,
): Promise<BidirectionalSyncResult> {
  const { client, git, branch } = opts;
  const nvRef = opts.nvRef ?? branch;
  const watermarkRef = opts.watermarkRef ?? defaultWatermarkRef(branch);
  const strategy: DivergenceStrategy = opts.strategy ?? "nanoversion-rebase";
  const prBranch = opts.prBranch ?? `nv/${branch}`;
  const dryRun = opts.dryRun ?? false;
  const gitFullRef = opts.gitRef ?? (branch.startsWith("refs/") ? branch : `refs/heads/${branch}`);

  opts.onProgress?.({
    phase: "inspect",
    message: `Comparing git ${branch} and nanoversion ${nvRef}`,
  });

  const [gitTip, nvTip, wmRead] = await Promise.all([
    git.revParseCommit(gitFullRef),
    client.getRef(nvRef),
    readWatermark(client, watermarkRef),
  ]);
  const wm = wmRead.state;

  if (gitTip === null && nvTip === null) {
    return {
      direction: "bidirectional",
      status: "up-to-date",
      branch,
      nvRef,
      gitSha: null,
      nvId: null,
      commitsImported: 0,
      commitsExported: 0,
      rebased: false,
      pushed: false,
      dryRun,
    };
  }

  if (gitTip !== null && nvTip === null) {
    const res = await syncGitToNanoversion({
      client,
      git,
      branch,
      gitRef: opts.gitRef,
      nvRef,
      watermarkRef,
      mode: opts.mode,
      pathFilter: opts.pathFilter,
      transformMessage: opts.transformMessage,
      onProgress: opts.onProgress,
      dryRun,
    });
    return {
      direction: "bidirectional",
      status: res.status === "dry-run" ? "dry-run" : res.status === "up-to-date" ? "up-to-date" : "git-to-nv",
      branch,
      nvRef,
      gitSha: res.gitSha,
      nvId: res.nvId,
      commitsImported: res.commitsImported,
      commitsExported: 0,
      rebased: res.rebased,
      pushed: false,
      dryRun,
    };
  }

  if (gitTip === null && nvTip !== null) {
    const res = await syncNanoversionToGit({
      client,
      git,
      branch,
      nvRef,
      watermarkRef,
      remote: opts.remote,
      push: opts.push,
      pathFilter: opts.pathFilter,
      transformMessage: opts.transformMessage,
      onProgress: opts.onProgress,
      dryRun,
    });
    return {
      direction: "bidirectional",
      status: res.status === "dry-run" ? "dry-run" : res.status === "up-to-date" ? "up-to-date" : "nv-to-git",
      branch,
      nvRef,
      gitSha: res.gitSha,
      nvId: res.nvId,
      commitsImported: 0,
      commitsExported: res.commitsExported,
      rebased: false,
      pushed: res.pushed,
      dryRun,
    };
  }

  const activeGitTip = gitTip!;
  const activeNvTip = nvTip!;

  if (
    wm !== null &&
    ((wm.gitSha === activeGitTip && wm.nvId === activeNvTip) ||
      wm.commitMap[activeGitTip] === activeNvTip)
  ) {
    return {
      direction: "bidirectional",
      status: "up-to-date",
      branch,
      nvRef,
      gitSha: activeGitTip,
      nvId: activeNvTip,
      commitsImported: 0,
      commitsExported: 0,
      rebased: false,
      pushed: false,
      dryRun,
    };
  }

  let gitAhead: boolean;
  let nvAhead: boolean;

  if (wm !== null) {
    gitAhead = activeGitTip !== wm.gitSha;
    nvAhead = activeNvTip !== wm.nvId;
  } else {
    const equal = await treesEqual(client, git, activeNvTip, activeGitTip, opts.pathFilter);
    if (equal) {
      if (!dryRun) {
        await writeWatermarkCas(client, watermarkRef, {
          branch,
          nvRef,
          gitSha: activeGitTip,
          nvId: activeNvTip,
        });
      }
      return {
        direction: "bidirectional",
        status: dryRun ? "dry-run" : "up-to-date",
        branch,
        nvRef,
        gitSha: activeGitTip,
        nvId: activeNvTip,
        commitsImported: 0,
        commitsExported: 0,
        rebased: false,
        pushed: false,
        dryRun,
      };
    }
    gitAhead = true;
    nvAhead = true;
  }

  if (!gitAhead && !nvAhead) {
    return {
      direction: "bidirectional",
      status: "up-to-date",
      branch,
      nvRef,
      gitSha: activeGitTip,
      nvId: activeNvTip,
      commitsImported: 0,
      commitsExported: 0,
      rebased: false,
      pushed: false,
      dryRun,
    };
  }

  if (gitAhead && !nvAhead) {
    const res = await syncGitToNanoversion({
      client,
      git,
      branch,
      gitRef: opts.gitRef,
      nvRef,
      watermarkRef,
      mode: opts.mode,
      pathFilter: opts.pathFilter,
      transformMessage: opts.transformMessage,
      onProgress: opts.onProgress,
      dryRun,
      updateWatermark: false,
    });
    if (dryRun) {
      return {
        direction: "bidirectional",
        status: "dry-run",
        branch,
        nvRef,
        gitSha: res.gitSha,
        nvId: res.nvId,
        commitsImported: res.commitsImported,
        commitsExported: 0,
        rebased: res.rebased,
        pushed: false,
        dryRun: true,
      };
    }
    if (!res.rebased || (await treesEqual(client, git, res.nvId, activeGitTip, opts.pathFilter))) {
      await writeWatermarkCas(client, watermarkRef, {
        branch,
        nvRef,
        gitSha: activeGitTip,
        nvId: res.nvId,
        addCommitMap: res.importedMap,
        addNvToGit: { [res.nvId]: activeGitTip },
      });
      return {
        direction: "bidirectional",
        status: res.commitsImported === 0 ? "up-to-date" : "git-to-nv",
        branch,
        nvRef,
        gitSha: activeGitTip,
        nvId: res.nvId,
        commitsImported: res.commitsImported,
        commitsExported: 0,
        rebased: res.rebased,
        pushed: false,
        dryRun: false,
      };
    }
    return reconcileExportBackToGit({
      opts,
      nvRef,
      watermarkRef,
      gitFullRef,
      activeGitTip,
      preRebaseNvTip: activeNvTip,
      reconciledNvId: res.nvId,
      wm,
      commitsImported: res.commitsImported,
      importedMap: res.importedMap,
    });
  }

  if (!gitAhead && nvAhead) {
    const res = await syncNanoversionToGit({
      client,
      git,
      branch,
      nvRef,
      watermarkRef,
      remote: opts.remote,
      push: opts.push,
      pathFilter: opts.pathFilter,
      transformMessage: opts.transformMessage,
      onProgress: opts.onProgress,
      dryRun,
    });
    return {
      direction: "bidirectional",
      status: res.status === "dry-run" ? "dry-run" : res.status === "up-to-date" ? "up-to-date" : "nv-to-git",
      branch,
      nvRef,
      gitSha: res.gitSha,
      nvId: res.nvId,
      commitsImported: 0,
      commitsExported: res.commitsExported,
      rebased: false,
      pushed: res.pushed,
      dryRun,
    };
  }

  if (strategy === "pr-branch") {
    const exported = await syncNanoversionToGit({
      client,
      git,
      branch,
      targetBranch: prBranch,
      nvRef,
      watermarkRef,
      remote: opts.remote,
      push: opts.push,
      forcePush: true,
      updateWatermark: false,
      pathFilter: opts.pathFilter,
      transformMessage: opts.transformMessage,
      onProgress: opts.onProgress,
      dryRun,
    });
    return {
      direction: "bidirectional",
      status: dryRun ? "dry-run" : "pr-branch",
      branch,
      nvRef,
      gitSha: activeGitTip,
      nvId: activeNvTip,
      commitsImported: 0,
      commitsExported: exported.commitsExported,
      rebased: false,
      pushed: exported.pushed,
      dryRun,
      prBranch,
      prBranchSha: exported.gitSha ?? undefined,
    };
  }

  let importRes: GitToNvResult;
  try {
    importRes = await syncGitToNanoversion({
      client,
      git,
      branch,
      gitRef: opts.gitRef,
      nvRef,
      watermarkRef,
      mode: opts.mode,
      pathFilter: opts.pathFilter,
      transformMessage: opts.transformMessage,
      onProgress: opts.onProgress,
      dryRun,
      updateWatermark: false,
    });
  } catch (err) {
    if (err instanceof BridgeConflictError && opts.conflictBranch) {
      if (dryRun) {
        return {
          direction: "bidirectional",
          status: "dry-run",
          branch,
          nvRef,
          gitSha: activeGitTip,
          nvId: activeNvTip,
          commitsImported: 0,
          commitsExported: 0,
          rebased: false,
          pushed: false,
          dryRun: true,
          conflictBranch: opts.conflictBranch,
          conflictPaths: err.paths,
        };
      }
      const conflictExport = await syncNanoversionToGit({
        client,
        git,
        branch,
        targetBranch: opts.conflictBranch,
        nvRef,
        watermarkRef,
        remote: opts.remote,
        push: opts.push,
        forcePush: true,
        updateWatermark: false,
        pathFilter: opts.pathFilter,
        transformMessage: opts.transformMessage,
        onProgress: opts.onProgress,
        dryRun: false,
      });
      return {
        direction: "bidirectional",
        status: "conflict",
        branch,
        nvRef,
        gitSha: activeGitTip,
        nvId: activeNvTip,
        commitsImported: 0,
        commitsExported: conflictExport.commitsExported,
        rebased: false,
        pushed: conflictExport.pushed,
        dryRun: false,
        conflictBranch: opts.conflictBranch,
        conflictBranchSha: conflictExport.gitSha ?? undefined,
        conflictPaths: err.paths,
      };
    }
    throw err;
  }

  if (dryRun) {
    return {
      direction: "bidirectional",
      status: "dry-run",
      branch,
      nvRef,
      gitSha: activeGitTip,
      nvId: importRes.nvId,
      commitsImported: importRes.commitsImported,
      commitsExported: 1,
      rebased: true,
      pushed: false,
      dryRun: true,
    };
  }

  if (await treesEqual(client, git, importRes.nvId, activeGitTip, opts.pathFilter)) {
    await writeWatermarkCas(client, watermarkRef, {
      branch,
      nvRef,
      gitSha: activeGitTip,
      nvId: importRes.nvId,
      addCommitMap: importRes.importedMap,
      addNvToGit: { [importRes.nvId]: activeGitTip },
    });
    return {
      direction: "bidirectional",
      status: "reconciled",
      branch,
      nvRef,
      gitSha: activeGitTip,
      nvId: importRes.nvId,
      commitsImported: importRes.commitsImported,
      commitsExported: 0,
      rebased: importRes.rebased,
      pushed: false,
      dryRun: false,
    };
  }

  return reconcileExportBackToGit({
    opts,
    nvRef,
    watermarkRef,
    gitFullRef,
    activeGitTip,
    preRebaseNvTip: activeNvTip,
    reconciledNvId: importRes.nvId,
    wm,
    commitsImported: importRes.commitsImported,
    importedMap: importRes.importedMap,
  });
}

async function reconcileExportBackToGit(params: {
  opts: SyncBidirectionalOptions;
  nvRef: string;
  watermarkRef: string;
  gitFullRef: string;
  activeGitTip: string;
  preRebaseNvTip: HashHex;
  reconciledNvId: HashHex;
  wm: BridgeWatermark | null;
  commitsImported: number;
  importedMap: Record<string, HashHex>;
}): Promise<BidirectionalSyncResult> {
  const { opts, nvRef, watermarkRef, gitFullRef, activeGitTip, preRebaseNvTip, reconciledNvId, wm } = params;
  const { client, git, branch } = opts;

  opts.onProgress?.({
    phase: "reconcile",
    message: `Exporting reconciled nanoversion tip ${reconciledNvId.slice(0, 12)} back to git ${branch}`,
    gitSha: activeGitTip,
    nvId: reconciledNvId,
  });

  const knownNvToGit = new Map<HashHex, string>();
  if (wm !== null) {
    for (const [k, v] of Object.entries(wm.nvToGit)) knownNvToGit.set(k, v);
    knownNvToGit.set(wm.nvId, wm.gitSha);
  }

  const divergedNvCommits = await collectChangesetsToExport(client, git, preRebaseNvTip, knownNvToGit);
  const caches = createExportCaches();
  const exportedMap: Record<HashHex, string> = {};
  const reverseMap: Record<string, HashHex> = { ...params.importedMap };

  for (let i = 0; i < divergedNvCommits.length; i++) {
    const cs = divergedNvCommits[i]!;
    const firstParentGit = cs.parents.length > 0 ? (knownNvToGit.get(cs.parents[0]!) ?? null) : null;
    const { treeSha: gitTreeSha, fileMap } = await materializeChangesetGitTree(
      client,
      git,
      cs,
      firstParentGit,
      caches,
      opts.pathFilter,
    );

    const parents: string[] = [];
    for (const p of cs.parents) {
      const mapped = knownNvToGit.get(p);
      if (mapped && !parents.includes(mapped)) parents.push(mapped);
    }

    const identity = parseAuthorIdentity(cs.author);
    const gitDate = formatGitDateFromMs(cs.timeMs);
    const message = opts.transformMessage
      ? opts.transformMessage(cs.message, {
          direction: "nv-to-git",
          branch,
          nvRef,
          nvId: cs.id,
          author: cs.author,
        })
      : cs.message;

    const commitSha = await git.commitTree({
      treeSha: gitTreeSha,
      parents,
      authorName: identity.name,
      authorEmail: identity.email,
      authorDate: gitDate,
      committerName: identity.name,
      committerEmail: identity.email,
      committerDate: gitDate,
      message,
    });

    caches.gitCommitFiles.set(commitSha, fileMap);
    knownNvToGit.set(cs.id, commitSha);
    exportedMap[cs.id] = commitSha;
    reverseMap[commitSha] = cs.id;
  }

  const nvSideGitTip = knownNvToGit.get(preRebaseNvTip);
  const reconciledCs = await client.getChangeset(reconciledNvId);

  // Materialize reconciledNvId's tree by walking changesets from knownNvToGit (immune to uncheckpointed combiner trees)
  const remainingReconciled = await collectChangesetsToExport(client, git, reconciledNvId, new Map(knownNvToGit));
  let reconciledGitTree: string;
  if (remainingReconciled.length === 0) {
    const existingGit = knownNvToGit.get(reconciledNvId);
    if (existingGit) {
      const fm = await loadGitFileMap(git, existingGit, caches, opts.pathFilter);
      reconciledGitTree = await buildGitTreeFromFileMap(git, fm, caches);
    } else {
      const reconciledRootTree = await client.getRootTree(reconciledNvId);
      reconciledGitTree = await exportNvTreeToGit(client, git, reconciledNvId, reconciledRootTree, caches, opts.pathFilter);
    }
  } else {
    const tempMap = new Map<HashHex, GitFileMap>();
    let lastTree = "";
    for (const cs of remainingReconciled) {
      let baseFiles: GitFileMap | null = null;
      if (cs.parents.length === 0) {
        baseFiles = new Map();
      } else {
        const p0 = cs.parents[0]!;
        const inTemp = tempMap.get(p0);
        if (inTemp) {
          baseFiles = new Map(inTemp);
        } else {
          const p0Git = knownNvToGit.get(p0);
          if (p0Git) {
            baseFiles = await loadGitFileMap(git, p0Git, caches, opts.pathFilter);
          }
        }
      }
      if (baseFiles === null) {
        const rt = await client.getRootTree(cs.id);
        lastTree = await exportNvTreeToGit(client, git, cs.id, rt, caches, opts.pathFilter);
        const entries = await git.lsTree(lastTree);
        const fm: GitFileMap = new Map();
        for (const e of entries) fm.set(e.path, { kind: e.kind, sha: e.sha });
        tempMap.set(cs.id, fm);
      } else {
        const missingBlobs: HashHex[] = [];
        const seen = new Set<HashHex>();
        for (const change of cs.changes) {
          if (opts.pathFilter && !opts.pathFilter(change.path)) continue;
          if (change.op === "put" && !caches.nvBlobToGit.has(change.blob) && !seen.has(change.blob)) {
            seen.add(change.blob);
            missingBlobs.push(change.blob);
          }
        }
        if (missingBlobs.length > 0) {
          const fetched = await client.getObjects(missingBlobs.map((hash) => ({ namespace: "blob" as const, hash })));
          for (let i = 0; i < missingBlobs.length; i++) {
            const raw = fetched[i];
            if (raw === null || raw === undefined) {
              throw new NanoversionError(`missing blob object ${missingBlobs[i]!}`, { code: "missing", status: 404 });
            }
            caches.nvBlobToGit.set(missingBlobs[i]!, await git.hashObject(raw));
          }
        }
        for (const change of cs.changes) {
          if (opts.pathFilter && !opts.pathFilter(change.path)) continue;
          if (change.op === "delete") baseFiles.delete(change.path);
          else baseFiles.set(change.path, { kind: change.kind, sha: caches.nvBlobToGit.get(change.blob)! });
        }
        tempMap.set(cs.id, baseFiles);
        if (cs.id === reconciledNvId) {
          lastTree = await buildGitTreeFromFileMap(git, baseFiles, caches);
        }
      }
    }
    reconciledGitTree = lastTree;
  }

  const mergeParents =
    nvSideGitTip && nvSideGitTip !== activeGitTip ? [activeGitTip, nvSideGitTip] : [activeGitTip];
  const identity = parseAuthorIdentity(reconciledCs.author);
  const gitDate = formatGitDateFromMs(Math.max(reconciledCs.timeMs, Date.now()));
  const rawMergeMessage = `Sync nanoversion ${nvRef}@${reconciledNvId.slice(0, 12)} into ${branch}\n`;
  const mergeMessage = opts.transformMessage
    ? opts.transformMessage(rawMergeMessage, {
        direction: "nv-to-git",
        branch,
        nvRef,
        gitSha: activeGitTip,
        nvId: reconciledNvId,
        author: reconciledCs.author,
      })
    : rawMergeMessage;

  const reconciledGitSha = await git.commitTree({
    treeSha: reconciledGitTree,
    parents: mergeParents,
    authorName: identity.name,
    authorEmail: identity.email,
    authorDate: gitDate,
    committerName: identity.name,
    committerEmail: identity.email,
    committerDate: gitDate,
    message: mergeMessage,
  });

  await git.updateRef(gitFullRef, reconciledGitSha, activeGitTip);

  let pushed = false;
  if (opts.push && opts.remote) {
    opts.onProgress?.({
      phase: "push",
      message: `Pushing reconciled ${branch} to ${opts.remote}`,
      gitSha: reconciledGitSha,
      nvId: reconciledNvId,
    });
    await git.push(opts.remote, `${gitFullRef}:${gitFullRef}`);
    pushed = true;
  }

  exportedMap[reconciledNvId] = reconciledGitSha;
  reverseMap[reconciledGitSha] = reconciledNvId;

  await writeWatermarkCas(client, watermarkRef, {
    branch,
    nvRef,
    gitSha: reconciledGitSha,
    nvId: reconciledNvId,
    addCommitMap: reverseMap,
    addNvToGit: exportedMap,
  });

  opts.onProgress?.({
    phase: "done",
    message: `Reconciled ${branch}@${reconciledGitSha.slice(0, 12)} with ${nvRef}@${reconciledNvId.slice(0, 12)}`,
    gitSha: reconciledGitSha,
    nvId: reconciledNvId,
  });

  return {
    direction: "bidirectional",
    status: "reconciled",
    branch,
    nvRef,
    gitSha: reconciledGitSha,
    nvId: reconciledNvId,
    commitsImported: params.commitsImported,
    commitsExported: divergedNvCommits.length + 1,
    rebased: true,
    pushed,
    dryRun: false,
  };
}

export class GitHubBridge {
  readonly client: NanoversionClient;
  readonly git: GitRepo;
  readonly branch: string;
  readonly nvRef: string;
  readonly watermarkRef: string;
  readonly remote?: string;
  readonly pathFilter?: (path: string) => boolean;
  readonly transformMessage?: (message: string, ctx: MessageTransformContext) => string;
  readonly onProgress?: (event: BridgeProgressEvent) => void;

  constructor(options: {
    client: NanoversionClient | string;
    git: GitRepo | string;
    branch?: string;
    nvRef?: string;
    watermarkRef?: string;
    remote?: string;
    token?: string;
    pathFilter?: (path: string) => boolean;
    transformMessage?: (message: string, ctx: MessageTransformContext) => string;
    onProgress?: (event: BridgeProgressEvent) => void;
  }) {
    this.client =
      typeof options.client === "string"
        ? new NanoversionClient({ url: options.client, token: options.token })
        : options.client;
    this.git = typeof options.git === "string" ? new GitRepo(options.git) : options.git;
    this.branch = options.branch ?? "main";
    this.nvRef = options.nvRef ?? this.branch;
    this.watermarkRef = options.watermarkRef ?? defaultWatermarkRef(this.branch);
    this.remote = options.remote;
    this.pathFilter = options.pathFilter;
    this.transformMessage = options.transformMessage;
    this.onProgress = options.onProgress;
  }

  readWatermark(): Promise<{ hash: HashHex | null; state: BridgeWatermark | null }> {
    return readWatermark(this.client, this.watermarkRef);
  }

  syncGitToNanoversion(
    overrides?: Partial<Omit<SyncGitToNanoversionOptions, "client" | "git">>,
  ): Promise<GitToNvResult> {
    return syncGitToNanoversion({
      client: this.client,
      git: this.git,
      branch: overrides?.branch ?? this.branch,
      nvRef: overrides?.nvRef ?? this.nvRef,
      watermarkRef: overrides?.watermarkRef ?? this.watermarkRef,
      pathFilter: overrides?.pathFilter ?? this.pathFilter,
      transformMessage: overrides?.transformMessage ?? this.transformMessage,
      onProgress: overrides?.onProgress ?? this.onProgress,
      mode: overrides?.mode,
      dryRun: overrides?.dryRun,
      updateWatermark: overrides?.updateWatermark,
    });
  }

  syncNanoversionToGit(
    overrides?: Partial<Omit<SyncNanoversionToGitOptions, "client" | "git">>,
  ): Promise<NvToGitResult> {
    return syncNanoversionToGit({
      client: this.client,
      git: this.git,
      branch: overrides?.branch ?? this.branch,
      targetBranch: overrides?.targetBranch,
      nvRef: overrides?.nvRef ?? this.nvRef,
      watermarkRef: overrides?.watermarkRef ?? this.watermarkRef,
      remote: overrides?.remote ?? this.remote,
      push: overrides?.push,
      forcePush: overrides?.forcePush,
      updateWatermark: overrides?.updateWatermark,
      pathFilter: overrides?.pathFilter ?? this.pathFilter,
      transformMessage: overrides?.transformMessage ?? this.transformMessage,
      onProgress: overrides?.onProgress ?? this.onProgress,
      dryRun: overrides?.dryRun,
    });
  }

  syncBidirectional(
    overrides?: Partial<Omit<SyncBidirectionalOptions, "client" | "git">>,
  ): Promise<BidirectionalSyncResult> {
    return syncBidirectional({
      client: this.client,
      git: this.git,
      branch: overrides?.branch ?? this.branch,
      nvRef: overrides?.nvRef ?? this.nvRef,
      watermarkRef: overrides?.watermarkRef ?? this.watermarkRef,
      mode: overrides?.mode,
      strategy: overrides?.strategy,
      prBranch: overrides?.prBranch,
      conflictBranch: overrides?.conflictBranch,
      remote: overrides?.remote ?? this.remote,
      push: overrides?.push,
      pathFilter: overrides?.pathFilter ?? this.pathFilter,
      transformMessage: overrides?.transformMessage ?? this.transformMessage,
      onProgress: overrides?.onProgress ?? this.onProgress,
      dryRun: overrides?.dryRun,
    });
  }

  syncBranches(
    overrides: Partial<Omit<SyncBranchesOptions, "client" | "git">> & { patterns: string[] },
  ): Promise<SyncBranchesResult> {
    return syncBranches({
      client: this.client,
      git: this.git,
      patterns: overrides.patterns,
      direction: overrides.direction,
      mode: overrides.mode,
      strategy: overrides.strategy,
      prBranchPrefix: overrides.prBranchPrefix,
      conflictBranchPrefix: overrides.conflictBranchPrefix,
      remote: overrides.remote ?? this.remote,
      includeRemoteBranches: overrides.includeRemoteBranches,
      push: overrides.push,
      forcePush: overrides.forcePush,
      dryRun: overrides.dryRun,
      pathFilter: overrides.pathFilter ?? this.pathFilter,
      transformMessage: overrides.transformMessage ?? this.transformMessage,
      onProgress: overrides.onProgress ?? this.onProgress,
    });
  }
}

export function isInternalBridgeRef(refName: string, extraPrefixes: string[] = []): boolean {
  if (
    refName === "" ||
    refName === "HEAD" ||
    refName === "bridge" ||
    refName.startsWith("bridge/") ||
    refName === "nv" ||
    refName.startsWith("nv/")
  ) {
    return true;
  }
  for (const prefix of extraPrefixes) {
    if (!prefix) continue;
    const trimmed = prefix.endsWith("/") ? prefix.slice(0, -1) : prefix;
    if (refName === trimmed || refName.startsWith(prefix)) {
      return true;
    }
  }
  return false;
}

export function matchBranchPattern(branch: string, pattern: string): boolean {
  const trimmed = pattern.trim();
  if (!trimmed) return false;
  let re = "^";
  let i = 0;
  while (i < trimmed.length) {
    const ch = trimmed[i]!;
    if (ch === "*") {
      if (trimmed[i + 1] === "*") {
        if (trimmed[i + 2] === "/") {
          re += "(?:.*/)?";
          i += 3;
        } else {
          re += ".*";
          i += 2;
        }
      } else {
        re += "[^/]*";
        i += 1;
      }
    } else if (ch === "?") {
      re += "[^/]";
      i += 1;
    } else {
      re += ch.replace(/[.+^${}()|[\]\\]/g, "\\$&");
      i += 1;
    }
  }
  re += "$";
  return new RegExp(re).test(branch);
}

function normalizePatterns(patterns: string[]): string[] {
  const normalized = patterns.map((p) => p.trim()).filter((p) => p.length > 0);
  if (normalized.length === 0) {
    throw new Error("syncBranches requires at least one non-empty branch pattern");
  }
  return normalized;
}

async function collectGitBranchMaps(
  git: GitRepo,
  remote?: string,
  includeRemoteBranches?: boolean,
): Promise<{ localBranches: Map<string, string>; remoteBranches: Map<string, string> }> {
  const localBranches = new Map<string, string>();
  const remoteBranches = new Map<string, string>();

  const localRefs = await git.forEachRef("refs/heads/");
  for (const ref of localRefs) {
    if (!ref.name.startsWith("refs/heads/")) continue;
    localBranches.set(ref.name.slice("refs/heads/".length), ref.sha);
  }

  const shouldIncludeRemote = includeRemoteBranches ?? Boolean(remote);
  if (remote && shouldIncludeRemote) {
    const remotePrefix = `refs/remotes/${remote}/`;
    const remoteRefs = await git.forEachRef(remotePrefix);
    for (const ref of remoteRefs) {
      if (!ref.name.startsWith(remotePrefix)) continue;
      const name = ref.name.slice(remotePrefix.length);
      if (!name || name === "HEAD") continue;
      remoteBranches.set(name, ref.sha);
    }
  }

  return { localBranches, remoteBranches };
}

export async function discoverBranches(opts: DiscoverBranchesOptions): Promise<string[]> {
  const patterns = normalizePatterns(opts.patterns);
  const direction: SyncDirection = opts.direction ?? "bidirectional";
  const extraPrefixes = opts.excludePrefixes ?? [];
  const candidates = new Set<string>();

  if ((direction === "git-to-nv" || direction === "bidirectional") && opts.git) {
    const git = typeof opts.git === "string" ? new GitRepo(opts.git) : opts.git;
    const { localBranches, remoteBranches } = await collectGitBranchMaps(
      git,
      opts.remote,
      opts.includeRemoteBranches,
    );
    for (const name of localBranches.keys()) candidates.add(name);
    for (const name of remoteBranches.keys()) candidates.add(name);
  }

  if ((direction === "nv-to-git" || direction === "bidirectional") && opts.client) {
    const client =
      typeof opts.client === "string"
        ? new NanoversionClient({ url: opts.client, token: opts.token })
        : opts.client;
    const nvRefs = await client.listRefs();
    for (const ref of nvRefs) {
      candidates.add(ref.name);
    }
  }

  const matched: string[] = [];
  for (const name of candidates) {
    if (isInternalBridgeRef(name, extraPrefixes)) continue;
    if (patterns.some((pattern) => matchBranchPattern(name, pattern))) {
      matched.push(name);
    }
  }
  matched.sort(compareUtf8Paths);
  return matched;
}

export async function syncBranches(opts: SyncBranchesOptions): Promise<SyncBranchesResult> {
  const patterns = normalizePatterns(opts.patterns);
  const client =
    typeof opts.client === "string"
      ? new NanoversionClient({ url: opts.client, token: opts.token })
      : opts.client;
  const git = typeof opts.git === "string" ? new GitRepo(opts.git) : opts.git;
  const direction: SyncDirection = opts.direction ?? "bidirectional";
  const strategy: DivergenceStrategy = opts.strategy ?? "nanoversion-rebase";
  const prBranchPrefix = opts.prBranchPrefix ?? "nv/";
  const conflictBranchPrefix = opts.conflictBranchPrefix;
  const dryRun = opts.dryRun ?? false;

  const extraPrefixes: string[] = [];
  if (prBranchPrefix) extraPrefixes.push(prBranchPrefix);
  if (conflictBranchPrefix) extraPrefixes.push(conflictBranchPrefix);

  opts.onProgress?.({
    phase: "inspect",
    message: `Discovering branches matching ${patterns.join(", ")} (${direction})`,
  });

  const { localBranches, remoteBranches } = await collectGitBranchMaps(
    git,
    opts.remote,
    opts.includeRemoteBranches,
  );

  const candidates = new Set<string>();
  if (direction === "git-to-nv" || direction === "bidirectional") {
    for (const name of localBranches.keys()) candidates.add(name);
    for (const name of remoteBranches.keys()) candidates.add(name);
  }
  if (direction === "nv-to-git" || direction === "bidirectional") {
    const nvRefs = await client.listRefs();
    for (const ref of nvRefs) {
      candidates.add(ref.name);
    }
  }

  const matchedBranches: string[] = [];
  for (const name of candidates) {
    if (isInternalBridgeRef(name, extraPrefixes)) continue;
    if (patterns.some((pattern) => matchBranchPattern(name, pattern))) {
      matchedBranches.push(name);
    }
  }
  matchedBranches.sort(compareUtf8Paths);

  const branches: BranchSyncEntry[] = [];

  for (let i = 0; i < matchedBranches.length; i++) {
    const branch = matchedBranches[i]!;
    const nvRef = branch;
    const watermarkRef = defaultWatermarkRef(branch);

    opts.onProgress?.({
      phase: "inspect",
      message: `Syncing branch ${i + 1}/${matchedBranches.length}: ${branch}`,
      current: i + 1,
      total: matchedBranches.length,
    });

    let gitRefOverride: string | undefined;
    if (
      (direction === "git-to-nv" || direction === "bidirectional") &&
      !localBranches.has(branch) &&
      remoteBranches.has(branch) &&
      opts.remote
    ) {
      const remoteSha = remoteBranches.get(branch)!;
      if (dryRun) {
        gitRefOverride = `refs/remotes/${opts.remote}/${branch}`;
      } else {
        await git.updateRef(`refs/heads/${branch}`, remoteSha, null);
        localBranches.set(branch, remoteSha);
      }
    }

    if (direction === "git-to-nv") {
      try {
        const res = await syncGitToNanoversion({
          client,
          git,
          branch,
          gitRef: gitRefOverride,
          nvRef,
          watermarkRef,
          mode: opts.mode,
          pathFilter: opts.pathFilter,
          transformMessage: opts.transformMessage,
          onProgress: opts.onProgress,
          dryRun,
        });
        branches.push({
          branch,
          nvRef,
          direction,
          status: res.status,
          gitSha: res.gitSha,
          nvId: res.nvId,
          commitsImported: res.commitsImported,
          commitsExported: 0,
          rebased: res.rebased,
          pushed: false,
          dryRun: res.dryRun,
          result: res,
        });
      } catch (err) {
        if (err instanceof BridgeConflictError) {
          branches.push({
            branch,
            nvRef,
            direction,
            status: "conflict",
            gitSha: err.gitSha,
            nvId: err.nvId,
            commitsImported: 0,
            commitsExported: 0,
            rebased: false,
            pushed: false,
            dryRun,
            conflictPaths: [...err.paths],
            error: err.message,
          });
        } else {
          throw err;
        }
      }
    } else if (direction === "nv-to-git") {
      const usePrBranch = strategy === "pr-branch";
      const targetBranch = usePrBranch ? `${prBranchPrefix}${branch}` : branch;
      const res = await syncNanoversionToGit({
        client,
        git,
        branch,
        targetBranch,
        nvRef,
        watermarkRef,
        remote: opts.remote,
        push: opts.push,
        forcePush: usePrBranch ? (opts.forcePush ?? true) : opts.forcePush,
        updateWatermark: usePrBranch ? false : true,
        pathFilter: opts.pathFilter,
        transformMessage: opts.transformMessage,
        onProgress: opts.onProgress,
        dryRun,
      });
      const entryStatus: BranchSyncStatus =
        usePrBranch && res.status === "synced" ? "pr-branch" : res.status;
      branches.push({
        branch,
        nvRef,
        direction,
        status: entryStatus,
        gitSha: res.gitSha,
        nvId: res.nvId,
        commitsImported: 0,
        commitsExported: res.commitsExported,
        rebased: false,
        pushed: res.pushed,
        dryRun: res.dryRun,
        targetBranch,
        prBranch: usePrBranch ? targetBranch : undefined,
        prBranchSha: usePrBranch ? (res.gitSha ?? undefined) : undefined,
        result: res,
      });
    } else {
      const prBranch = `${prBranchPrefix}${branch}`;
      const conflictBranch = conflictBranchPrefix ? `${conflictBranchPrefix}${branch}` : undefined;
      try {
        const res = await syncBidirectional({
          client,
          git,
          branch,
          gitRef: gitRefOverride,
          nvRef,
          watermarkRef,
          mode: opts.mode,
          strategy,
          prBranch,
          conflictBranch,
          remote: opts.remote,
          push: opts.push,
          pathFilter: opts.pathFilter,
          transformMessage: opts.transformMessage,
          onProgress: opts.onProgress,
          dryRun,
        });
        branches.push({
          branch,
          nvRef,
          direction,
          status: res.status,
          gitSha: res.gitSha,
          nvId: res.nvId,
          commitsImported: res.commitsImported,
          commitsExported: res.commitsExported,
          rebased: res.rebased,
          pushed: res.pushed,
          dryRun: res.dryRun,
          prBranch: res.prBranch,
          prBranchSha: res.prBranchSha,
          conflictBranch: res.conflictBranch,
          conflictBranchSha: res.conflictBranchSha,
          conflictPaths: res.conflictPaths,
          result: res,
        });
      } catch (err) {
        if (err instanceof BridgeConflictError) {
          branches.push({
            branch,
            nvRef,
            direction,
            status: "conflict",
            gitSha: err.gitSha,
            nvId: err.nvId,
            commitsImported: 0,
            commitsExported: 0,
            rebased: false,
            pushed: false,
            dryRun,
            conflictPaths: [...err.paths],
            error: err.message,
          });
        } else {
          throw err;
        }
      }
    }
  }

  const summary: SyncBranchesSummary = {
    total: branches.length,
    synced: 0,
    upToDate: 0,
    prBranches: 0,
    conflicts: 0,
    dryRun: 0,
  };

  for (const entry of branches) {
    if (entry.status === "up-to-date") {
      summary.upToDate++;
    } else if (entry.status === "conflict") {
      summary.conflicts++;
    } else if (entry.status === "pr-branch") {
      summary.prBranches++;
    } else if (entry.status === "dry-run") {
      summary.dryRun++;
    } else {
      summary.synced++;
    }
  }

  let overallStatus: SyncBranchesResult["status"];
  if (dryRun) {
    overallStatus = "dry-run";
  } else if (branches.length === 0) {
    overallStatus = "up-to-date";
  } else if (summary.conflicts > 0) {
    overallStatus = summary.conflicts === branches.length ? "conflict" : "partial-conflict";
  } else if (summary.synced > 0) {
    overallStatus = "synced";
  } else if (summary.prBranches > 0) {
    overallStatus = "pr-branch";
  } else {
    overallStatus = "up-to-date";
  }

  opts.onProgress?.({
    phase: "done",
    message: `Synced ${summary.total} branch(es): ${summary.synced} synced, ${summary.upToDate} up-to-date, ${summary.prBranches} pr-branch, ${summary.conflicts} conflict(s)`,
  });

  return {
    direction,
    strategy,
    patterns,
    status: overallStatus,
    branches,
    summary,
    dryRun,
  };
}

export async function openPullRequest(
  opts: OpenPullRequestOptions,
): Promise<OpenPullRequestResult> {
  const fetchImpl = opts.fetch ?? globalThis.fetch.bind(globalThis);
  const apiBase = (opts.apiUrl ?? "https://api.github.com").replace(/\/+$/, "");
  const [owner, repo] = opts.repository.split("/");
  if (!owner || !repo) {
    throw new Error(`invalid repository format (expected owner/name): ${opts.repository}`);
  }

  const headers: Record<string, string> = {
    authorization: `Bearer ${opts.token}`,
    accept: "application/vnd.github+json",
    "x-github-api-version": "2022-11-28",
    "content-type": "application/json",
    "user-agent": "nanoversion-bridge",
  };

  const listUrl = `${apiBase}/repos/${encodeURIComponent(owner)}/${encodeURIComponent(repo)}/pulls?state=open&head=${encodeURIComponent(`${owner}:${opts.head}`)}&base=${encodeURIComponent(opts.base)}`;
  const listResp = await fetchImpl(listUrl, { method: "GET", headers });
  if (!listResp.ok) {
    throw new Error(`GitHub list PRs failed (${listResp.status}): ${await listResp.text()}`);
  }
  const existing = (await listResp.json()) as Array<{ number: number; html_url: string }>;
  if (existing.length > 0) {
    const pr = existing[0]!;
    const patchUrl = `${apiBase}/repos/${encodeURIComponent(owner)}/${encodeURIComponent(repo)}/pulls/${pr.number}`;
    const patchResp = await fetchImpl(patchUrl, {
      method: "PATCH",
      headers,
      body: JSON.stringify({ title: opts.title, body: opts.body }),
    });
    if (!patchResp.ok) {
      throw new Error(`GitHub update PR #${pr.number} failed (${patchResp.status}): ${await patchResp.text()}`);
    }
    return { number: pr.number, url: pr.html_url, created: false };
  }

  const createUrl = `${apiBase}/repos/${encodeURIComponent(owner)}/${encodeURIComponent(repo)}/pulls`;
  const createResp = await fetchImpl(createUrl, {
    method: "POST",
    headers,
    body: JSON.stringify({
      title: opts.title,
      body: opts.body,
      head: opts.head,
      base: opts.base,
    }),
  });
  if (!createResp.ok) {
    throw new Error(`GitHub create PR failed (${createResp.status}): ${await createResp.text()}`);
  }
  const created = (await createResp.json()) as { number: number; html_url: string };
  return { number: created.number, url: created.html_url, created: true };
}

function parseEnvBool(value: string | undefined, defaultValue: boolean): boolean {
  if (value === undefined || value === "") return defaultValue;
  const lower = value.toLowerCase();
  if (lower === "1" || lower === "true" || lower === "yes") return true;
  if (lower === "0" || lower === "false" || lower === "no") return false;
  return defaultValue;
}

export function resolveNanoversionUrl(env: Record<string, string | undefined>): string {
  const rawUrl = env.NV_URL?.trim();
  const repo = env.NV_REPO?.trim();
  if (rawUrl && repo) {
    const trimmed = rawUrl.replace(/\/+$/, "");
    return trimmed.endsWith(`/${repo}`) ? trimmed : `${trimmed}/${repo}`;
  }
  if (rawUrl) return rawUrl.replace(/\/+$/, "");
  if (repo) return `https://nanoversion.nanocode.xyz/${repo}`;
  throw new Error("NV_URL or NV_REPO environment variable is required");
}

export async function runFromGitHubActions(
  overrides?: GitHubActionsRunOverrides,
): Promise<GitHubActionsRunResult> {
  const env = overrides?.env ?? process.env;
  const branch = env.GITHUB_REF_NAME || "main";
  const nvRef = env.NV_REF || branch;
  const direction = (env.NV_DIRECTION || "bidirectional") as SyncDirection;
  const strategy = (env.NV_STRATEGY || "nanoversion-rebase") as DivergenceStrategy;
  const mode = (env.NV_MODE || "commits") as ImportMode;
  const prBranch = env.NV_PR_BRANCH || `nv/${branch}`;
  const conflictBranch = env.NV_CONFLICT_BRANCH || undefined;
  const dryRun = parseEnvBool(env.NV_DRY_RUN, false);
  const push = parseEnvBool(env.NV_PUSH, !dryRun);
  const openPr = parseEnvBool(env.NV_OPEN_PR, true);
  const remote = env.NV_REMOTE || "origin";
  const gitDir = env.GITHUB_WORKSPACE || process.cwd();

  const client =
    overrides?.client ??
    new NanoversionClient({
      url: resolveNanoversionUrl(env),
      token: env.NV_TOKEN || undefined,
      fetch: overrides?.fetch,
    });
  const git = overrides?.git ?? new GitRepo(gitDir);

  const bridge = new GitHubBridge({
    client,
    git,
    branch,
    nvRef,
    remote,
    pathFilter: overrides?.pathFilter,
    transformMessage: overrides?.transformMessage,
    onProgress: overrides?.onProgress,
  });

  let sync: GitToNvResult | NvToGitResult | BidirectionalSyncResult;
  if (direction === "git-to-nv") {
    sync = await bridge.syncGitToNanoversion({ mode, dryRun });
  } else if (direction === "nv-to-git") {
    const targetBranch = env.NV_PR_BRANCH || branch;
    sync = await bridge.syncNanoversionToGit({
      targetBranch,
      push,
      forcePush: targetBranch !== branch,
      dryRun,
    });
  } else if (direction === "bidirectional") {
    sync = await bridge.syncBidirectional({
      mode,
      strategy,
      prBranch,
      conflictBranch,
      push,
      dryRun,
    });
  } else {
    throw new Error(`unsupported NV_DIRECTION: ${String(direction)}`);
  }

  let pullRequest: OpenPullRequestResult | undefined;
  const repository = env.GITHUB_REPOSITORY;
  const githubToken = env.GITHUB_TOKEN;

  if (!dryRun && openPr && repository && githubToken) {
    if (sync.direction === "bidirectional" && sync.status === "pr-branch" && sync.prBranch) {
      pullRequest = await openPullRequest({
        repository,
        token: githubToken,
        head: sync.prBranch,
        base: branch,
        title: `Sync nanoversion ${nvRef} into ${branch}`,
        body: `Exported ${sync.commitsExported} changeset(s) from nanoversion ref \`${nvRef}\` (tip \`${sync.nvId?.slice(0, 12)}\`).`,
        apiUrl: env.GITHUB_API_URL,
        fetch: overrides?.fetch,
      });
    } else if (
      sync.direction === "bidirectional" &&
      sync.status === "conflict" &&
      sync.conflictBranch
    ) {
      const paths = (sync.conflictPaths ?? []).map((p) => `- \`${p}\``).join("\n");
      pullRequest = await openPullRequest({
        repository,
        token: githubToken,
        head: sync.conflictBranch,
        base: branch,
        title: `Resolve nanoversion ${nvRef} conflict with ${branch}`,
        body: `Automatic 3-way rebase conflicted on the following path(s):\n\n${paths}\n\nNanoversion tip \`${sync.nvId?.slice(0, 12)}\` has been exported to \`${sync.conflictBranch}\` for manual resolution.`,
        apiUrl: env.GITHUB_API_URL,
        fetch: overrides?.fetch,
      });
    } else if (
      sync.direction === "nv-to-git" &&
      sync.status === "synced" &&
      sync.targetBranch !== branch &&
      sync.commitsExported > 0
    ) {
      pullRequest = await openPullRequest({
        repository,
        token: githubToken,
        head: sync.targetBranch,
        base: branch,
        title: `Sync nanoversion ${nvRef} into ${branch}`,
        body: `Exported ${sync.commitsExported} changeset(s) from nanoversion ref \`${nvRef}\` (tip \`${sync.nvId?.slice(0, 12)}\`).`,
        apiUrl: env.GITHUB_API_URL,
        fetch: overrides?.fetch,
      });
    }
  }

  return { sync, pullRequest };
}
