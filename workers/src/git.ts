import { toHex } from "./codec";
import { ApiError, type Inner, Repo, type UiEnv, parallel } from "./ui/api";
import { type ChangesetJson, type EntryJson, type EntryKind } from "./ui/wire";

const GIT_PATH = /^\/([a-z0-9][a-z0-9_-]{0,62})\.git(?:\/(.*))?$/;
const FETCH_PARALLEL = 16;
const COMMITS_MAX = 512;
const SIDEBAND_64K_CHUNK = 65500;
const SIDEBAND_1K_CHUNK = 995;
const CACHE_ENTRIES_MAX = 50000;
const GIT_COMMIT_TYPE = 1;
const GIT_TREE_TYPE = 2;
const GIT_BLOB_TYPE = 3;
const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder();

const blobShaCache = new Map<string, Uint8Array>();

interface GitObject {
  sha1Hex: string;
  sha1Bytes: Uint8Array;
  typeCode: number;
  body: Uint8Array;
}

interface RefMapping {
  gitRef: string;
  nvId: string;
  gitSha1Hex: string;
}

interface BuiltGraph {
  headRef: string;
  headSha1Hex: string;
  refs: RefMapping[];
  nvToGitCommit: Map<string, string>;
  gitCommitToNv: Map<string, string>;
  changesets: Map<string, ChangesetJson>;
  rootTrees: Map<string, string>;
  trees: Map<string, EntryJson[]>;
  commits: Map<string, GitObject>;
  treeObjects: Map<string, GitObject>;
  blobObjects: Map<string, GitObject>;
  nvTreeToGitSha: Map<string, Uint8Array>;
  nvBlobToGitSha: Map<string, Uint8Array>;
}

function rememberBlobSha(nvHash: string, sha1: Uint8Array): Uint8Array {
  if (blobShaCache.size >= CACHE_ENTRIES_MAX) blobShaCache.delete(blobShaCache.keys().next().value as string);
  blobShaCache.set(nvHash, sha1);
  return sha1;
}

function concatBytes(parts: Uint8Array[]): Uint8Array<ArrayBuffer> {
  let total = 0;
  for (const part of parts) total += part.length;
  const out = new Uint8Array(new ArrayBuffer(total));
  let offset = 0;
  for (const part of parts) {
    out.set(part, offset);
    offset += part.length;
  }
  return out;
}

async function sha1Digest(bytes: Uint8Array<ArrayBuffer>): Promise<Uint8Array> {
  return new Uint8Array(await crypto.subtle.digest("SHA-1", bytes));
}

async function gitObjectSha1(typeName: "blob" | "tree" | "commit", body: Uint8Array): Promise<Uint8Array> {
  const header = textEncoder.encode(typeName + " " + body.length + "\0");
  return sha1Digest(concatBytes([header, body]));
}

function modeOf(kind: EntryKind): string {
  if (kind === "dir") return "40000";
  if (kind === "exec") return "100755";
  if (kind === "link") return "120000";
  return "100644";
}

function compareBytes(left: Uint8Array, right: Uint8Array): number {
  const len = Math.min(left.length, right.length);
  for (let index = 0; index < len; index++) {
    const diff = left[index] - right[index];
    if (diff !== 0) return diff;
  }
  return left.length - right.length;
}

function sortTreeEntries(entries: EntryJson[]): EntryJson[] {
  const keyed = entries.map((entry) => ({
    entry,
    key: textEncoder.encode(entry.kind === "dir" ? entry.name + "/" : entry.name),
  }));
  keyed.sort((left, right) => compareBytes(left.key, right.key));
  return keyed.map((item) => item.entry);
}

function formatIdentity(raw: string): string {
  const cleaned = raw.replace(/[\r\n\0]/g, " ").trim();
  const match = cleaned.match(/^([^<>]+?)\s*<([^<>\s]+)>$/);
  if (match) {
    const name = match[1].trim() || "nanoversion";
    const email = match[2].trim();
    return name + " <" + email + ">";
  }
  const name = cleaned.replace(/[<>]/g, "").trim() || "nanoversion";
  const local = name.toLowerCase().replace(/[^a-z0-9._-]+/g, "-").replace(/^-+|-+$/g, "") || "nanoversion";
  return name + " <" + local + "@nanoversion.local>";
}

function unixSeconds(rawTime: number): number {
  if (!Number.isFinite(rawTime) || rawTime <= 0) return 0;
  return rawTime > 1e11 ? Math.floor(rawTime / 1000) : Math.floor(rawTime);
}

function pktLine(line: string): Uint8Array {
  const payload = textEncoder.encode(line);
  const length = (payload.length + 4).toString(16).padStart(4, "0");
  return concatBytes([textEncoder.encode(length), payload]);
}

function pktLineBinary(payload: Uint8Array): Uint8Array {
  const length = (payload.length + 4).toString(16).padStart(4, "0");
  return concatBytes([textEncoder.encode(length), payload]);
}

function packObjHeader(typeCode: number, size: number): Uint8Array {
  const bytes: number[] = [];
  let current = ((typeCode & 0x07) << 4) | (size & 0x0f);
  let rest = Math.floor(size / 16);
  while (rest > 0) {
    bytes.push(current | 0x80);
    current = rest & 0x7f;
    rest = Math.floor(rest / 128);
  }
  bytes.push(current);
  return new Uint8Array(bytes);
}

async function deflateZlib(data: Uint8Array): Promise<Uint8Array> {
  const stream = new CompressionStream("deflate");
  const writer = stream.writable.getWriter();
  const copy = new Uint8Array(new ArrayBuffer(data.length));
  copy.set(data);
  const writing = writer.write(copy).then(() => writer.close());
  const compressed = new Uint8Array(await new Response(stream.readable).arrayBuffer());
  await writing;
  return compressed;
}

async function readRequestBytes(request: Request): Promise<Uint8Array> {
  if (request.headers.get("content-encoding")?.toLowerCase() === "gzip" && request.body !== null) {
    const stream = request.body.pipeThrough(new DecompressionStream("gzip"));
    return new Uint8Array(await new Response(stream).arrayBuffer());
  }
  return new Uint8Array(await request.arrayBuffer());
}

function parseUploadPackRequest(bytes: Uint8Array): { wants: string[]; haves: Set<string>; caps: Set<string> } {
  const wants: string[] = [];
  const wantSet = new Set<string>();
  const haves = new Set<string>();
  const caps = new Set<string>();
  let offset = 0;
  let sawFirstWant = false;
  while (offset + 4 <= bytes.length) {
    const hexLen = textDecoder.decode(bytes.subarray(offset, offset + 4));
    offset += 4;
    if (hexLen === "0000" || hexLen === "0001" || hexLen === "0002") continue;
    const len = parseInt(hexLen, 16);
    if (!Number.isInteger(len) || len < 4 || offset + len - 4 > bytes.length) break;
    const payload = textDecoder.decode(bytes.subarray(offset, offset + len - 4)).replace(/\r?\n$/, "");
    offset += len - 4;
    if (payload.startsWith("want ")) {
      const parts = payload.slice(5).trim().split(/\s+/);
      const oid = parts[0] ?? "";
      if (/^[0-9a-f]{40}$/.test(oid) && !wantSet.has(oid)) {
        wantSet.add(oid);
        wants.push(oid);
      }
      if (!sawFirstWant) {
        sawFirstWant = true;
        for (let index = 1; index < parts.length; index++) {
          if (parts[index]) caps.add(parts[index]);
        }
      }
    } else if (payload.startsWith("have ")) {
      const oid = payload.slice(5).trim().split(/\s+/)[0] ?? "";
      if (/^[0-9a-f]{40}$/.test(oid)) haves.add(oid);
    } else if (payload === "done") {
      break;
    }
  }
  return { wants, haves, caps };
}

function toGitRefName(nvRef: string): string {
  return nvRef.startsWith("refs/") ? nvRef : "refs/heads/" + nvRef;
}

function pickHeadRef(refs: { name: string; id: string }[]): { name: string; id: string } {
  const main = refs.find((ref) => ref.name === "main" || ref.name === "refs/heads/main");
  if (main !== undefined) return main;
  const master = refs.find((ref) => ref.name === "master" || ref.name === "refs/heads/master");
  if (master !== undefined) return master;
  return refs[0];
}

async function buildGraph(repo: Repo, keepBodies: boolean): Promise<BuiltGraph | null> {
  const rawRefs = await repo.refs();
  if (rawRefs.length === 0) return null;
  const sortedRefs = rawRefs.slice().sort((left, right) => toGitRefName(left.name).localeCompare(toGitRefName(right.name)));
  const changesets = new Map<string, ChangesetJson>();
  let frontier = Array.from(new Set(sortedRefs.map((ref) => ref.id)));
  while (frontier.length > 0 && changesets.size < COMMITS_MAX) {
    const batch = frontier.filter((id) => !changesets.has(id)).slice(0, COMMITS_MAX - changesets.size);
    if (batch.length === 0) break;
    const fetched = await parallel(batch, FETCH_PARALLEL, (id) => repo.changeset(id));
    const next: string[] = [];
    for (const cs of fetched) {
      changesets.set(cs.id, cs);
      for (const parent of cs.parents) {
        if (!changesets.has(parent)) next.push(parent);
      }
    }
    frontier = Array.from(new Set(next));
  }
  const allCommitIds = Array.from(changesets.keys());
  const rootPairs = await parallel(allCommitIds, FETCH_PARALLEL, async (id) => [id, await repo.rootTree(id)] as const);
  const rootTrees = new Map<string, string>(rootPairs);
  const trees = new Map<string, EntryJson[]>();
  let treeWave = Array.from(new Set(rootTrees.values()));
  while (treeWave.length > 0) {
    const missing = treeWave.filter((hash) => !trees.has(hash));
    if (missing.length === 0) break;
    const fetched = await parallel(missing, FETCH_PARALLEL, async (hash) => [hash, await repo.tree(hash)] as const);
    const next: string[] = [];
    for (const [hash, entries] of fetched) {
      trees.set(hash, entries);
      for (const entry of entries) {
        if (entry.kind === "dir" && !trees.has(entry.hash)) next.push(entry.hash);
      }
    }
    treeWave = Array.from(new Set(next));
  }
  const allBlobHashes = new Set<string>();
  for (const entries of trees.values()) {
    for (const entry of entries) {
      if (entry.kind !== "dir") allBlobHashes.add(entry.hash);
    }
  }
  const nvBlobToGitSha = new Map<string, Uint8Array>();
  const blobObjects = new Map<string, GitObject>();
  const blobsToFetch: string[] = [];
  for (const hash of allBlobHashes) {
    if (!keepBodies) {
      const cached = blobShaCache.get(hash);
      if (cached !== undefined) {
        nvBlobToGitSha.set(hash, cached);
        continue;
      }
    }
    blobsToFetch.push(hash);
  }
  if (blobsToFetch.length > 0) {
    await parallel(blobsToFetch, FETCH_PARALLEL, async (hash) => {
      const body = await repo.blob(hash);
      const sha1Bytes = rememberBlobSha(hash, await gitObjectSha1("blob", body));
      nvBlobToGitSha.set(hash, sha1Bytes);
      if (keepBodies) {
        const sha1Hex = toHex(sha1Bytes);
        if (!blobObjects.has(sha1Hex)) {
          blobObjects.set(sha1Hex, { sha1Hex, sha1Bytes, typeCode: GIT_BLOB_TYPE, body });
        }
      }
    });
  }
  const nvTreeToGitSha = new Map<string, Uint8Array>();
  const treeObjects = new Map<string, GitObject>();
  const computeTree = async (nvHash: string): Promise<Uint8Array> => {
    const existing = nvTreeToGitSha.get(nvHash);
    if (existing !== undefined) return existing;
    const entries = sortTreeEntries(trees.get(nvHash) ?? []);
    const parts: Uint8Array[] = [];
    for (const entry of entries) {
      const childSha = entry.kind === "dir" ? await computeTree(entry.hash) : nvBlobToGitSha.get(entry.hash);
      if (childSha === undefined) throw new ApiError(500, "missing git object for " + entry.hash);
      parts.push(textEncoder.encode(modeOf(entry.kind) + " " + entry.name + "\0"), childSha);
    }
    const body = concatBytes(parts);
    const sha1Bytes = await gitObjectSha1("tree", body);
    nvTreeToGitSha.set(nvHash, sha1Bytes);
    if (keepBodies) {
      const sha1Hex = toHex(sha1Bytes);
      if (!treeObjects.has(sha1Hex)) {
        treeObjects.set(sha1Hex, { sha1Hex, sha1Bytes, typeCode: GIT_TREE_TYPE, body });
      }
    }
    return sha1Bytes;
  };
  for (const rootHash of new Set(rootTrees.values())) await computeTree(rootHash);
  const topoOrder: string[] = [];
  const visited = new Set<string>();
  const visit = (id: string): void => {
    if (visited.has(id)) return;
    visited.add(id);
    const cs = changesets.get(id);
    if (cs === undefined) return;
    for (const parent of cs.parents) {
      if (changesets.has(parent)) visit(parent);
    }
    topoOrder.push(id);
  };
  for (const ref of sortedRefs) visit(ref.id);
  const nvToGitCommit = new Map<string, string>();
  const gitCommitToNv = new Map<string, string>();
  const commits = new Map<string, GitObject>();
  for (const id of topoOrder) {
    const cs = changesets.get(id);
    if (cs === undefined) continue;
    const rootTreeHash = rootTrees.get(id);
    const rootTreeSha = rootTreeHash !== undefined ? nvTreeToGitSha.get(rootTreeHash) : undefined;
    if (rootTreeSha === undefined) throw new ApiError(500, "missing root tree for " + id);
    const lines: string[] = ["tree " + toHex(rootTreeSha)];
    for (const parent of cs.parents) {
      const parentGit = nvToGitCommit.get(parent);
      if (parentGit !== undefined) lines.push("parent " + parentGit);
    }
    const ident = formatIdentity(cs.author) + " " + unixSeconds(cs.time) + " +0000";
    lines.push("author " + ident);
    lines.push("committer " + ident);
    const msg = cs.message.endsWith("\n") ? cs.message : cs.message + "\n";
    const body = textEncoder.encode(lines.join("\n") + "\n\n" + msg);
    const sha1Bytes = await gitObjectSha1("commit", body);
    const sha1Hex = toHex(sha1Bytes);
    nvToGitCommit.set(id, sha1Hex);
    gitCommitToNv.set(sha1Hex, id);
    if (keepBodies) commits.set(sha1Hex, { sha1Hex, sha1Bytes, typeCode: GIT_COMMIT_TYPE, body });
  }
  const refs: RefMapping[] = [];
  for (const ref of sortedRefs) {
    const gitSha1Hex = nvToGitCommit.get(ref.id);
    if (gitSha1Hex !== undefined) {
      refs.push({ gitRef: toGitRefName(ref.name), nvId: ref.id, gitSha1Hex });
    }
  }
  if (refs.length === 0) return null;
  const head = pickHeadRef(sortedRefs);
  const headRef = toGitRefName(head.name);
  const headSha1Hex = nvToGitCommit.get(head.id) ?? refs[0].gitSha1Hex;
  return {
    headRef,
    headSha1Hex,
    refs,
    nvToGitCommit,
    gitCommitToNv,
    changesets,
    rootTrees,
    trees,
    commits,
    treeObjects,
    blobObjects,
    nvTreeToGitSha,
    nvBlobToGitSha,
  };
}

function collectWantedObjects(graph: BuiltGraph, wants: string[]): GitObject[] {
  const includedCommits = new Set<string>();
  const stack: string[] = [];
  for (const want of wants) {
    const nvId = graph.gitCommitToNv.get(want);
    if (nvId !== undefined && !includedCommits.has(nvId)) {
      includedCommits.add(nvId);
      stack.push(nvId);
    }
  }
  while (stack.length > 0) {
    const nvId = stack.pop() as string;
    const cs = graph.changesets.get(nvId);
    if (cs === undefined) continue;
    for (const parent of cs.parents) {
      if (graph.changesets.has(parent) && !includedCommits.has(parent)) {
        includedCommits.add(parent);
        stack.push(parent);
      }
    }
  }
  const objects = new Map<string, GitObject>();
  const seenTrees = new Set<string>();
  const addTree = (nvTreeHash: string): void => {
    if (seenTrees.has(nvTreeHash)) return;
    seenTrees.add(nvTreeHash);
    const treeSha = graph.nvTreeToGitSha.get(nvTreeHash);
    if (treeSha !== undefined) {
      const treeHex = toHex(treeSha);
      const treeObj = graph.treeObjects.get(treeHex);
      if (treeObj !== undefined) objects.set(treeHex, treeObj);
    }
    const entries = graph.trees.get(nvTreeHash) ?? [];
    for (const entry of entries) {
      if (entry.kind === "dir") {
        addTree(entry.hash);
      } else {
        const blobSha = graph.nvBlobToGitSha.get(entry.hash);
        if (blobSha !== undefined) {
          const blobHex = toHex(blobSha);
          const blobObj = graph.blobObjects.get(blobHex);
          if (blobObj !== undefined) objects.set(blobHex, blobObj);
        }
      }
    }
  };
  for (const nvId of includedCommits) {
    const gitSha = graph.nvToGitCommit.get(nvId);
    if (gitSha !== undefined) {
      const commitObj = graph.commits.get(gitSha);
      if (commitObj !== undefined) objects.set(gitSha, commitObj);
    }
    const rootTree = graph.rootTrees.get(nvId);
    if (rootTree !== undefined) addTree(rootTree);
  }
  return Array.from(objects.values());
}

async function buildPack(objects: GitObject[]): Promise<Uint8Array> {
  const header = new Uint8Array(12);
  header[0] = 0x50;
  header[1] = 0x41;
  header[2] = 0x43;
  header[3] = 0x4b;
  const view = new DataView(header.buffer);
  view.setUint32(4, 2, false);
  view.setUint32(8, objects.length, false);
  const encoded = await parallel(objects, FETCH_PARALLEL, async (obj) => {
    const compressed = await deflateZlib(obj.body);
    return concatBytes([packObjHeader(obj.typeCode, obj.body.length), compressed]);
  });
  const body = concatBytes([header, ...encoded]);
  const checksum = await sha1Digest(body);
  return concatBytes([body, checksum]);
}

function buildSideBandResponse(pack: Uint8Array, caps: Set<string>): Uint8Array {
  const nak = textEncoder.encode("0008NAK\n");
  const use64k = caps.has("side-band-64k");
  const use1k = !use64k && caps.has("side-band");
  if (!use64k && !use1k) return concatBytes([nak, pack]);
  const chunkMax = use64k ? SIDEBAND_64K_CHUNK : SIDEBAND_1K_CHUNK;
  const frames: Uint8Array[] = [nak];
  for (let offset = 0; offset < pack.length; offset += chunkMax) {
    const slice = pack.subarray(offset, Math.min(offset + chunkMax, pack.length));
    const bandPayload = new Uint8Array(1 + slice.length);
    bandPayload[0] = 1;
    bandPayload.set(slice, 1);
    frames.push(pktLineBinary(bandPayload));
  }
  frames.push(textEncoder.encode("0000"));
  return concatBytes(frames);
}

export async function handleGit(request: Request, _env: UiEnv, _context: ExecutionContext, inner: Inner): Promise<Response | null> {
  const url = new URL(request.url);
  const match = GIT_PATH.exec(url.pathname);
  if (match === null) return null;
  const repoName = match[1];
  const rest = match[2] ?? "";
  if (rest === "") {
    if (request.method === "GET" || request.method === "HEAD") {
      return new Response(null, { status: 302, headers: { location: "/" + repoName } });
    }
    return new Response("method not allowed\n", { status: 405, headers: { allow: "GET, HEAD" } });
  }
  if (rest === "git-receive-pack") {
    return new Response("read-only git mirror; push with nv\n", {
      status: 403,
      headers: { "content-type": "text/plain; charset=utf-8" },
    });
  }
  const repo = new Repo(repoName, url.origin, inner, request.headers.get("authorization"));
  try {
    if (rest === "info/refs") {
      if (request.method !== "GET" && request.method !== "HEAD") {
        return new Response("method not allowed\n", { status: 405, headers: { allow: "GET, HEAD" } });
      }
      const service = url.searchParams.get("service");
      if (service === "git-receive-pack") {
        return new Response("read-only git mirror; push with nv\n", {
          status: 403,
          headers: { "content-type": "text/plain; charset=utf-8" },
        });
      }
      if (service !== "git-upload-pack") {
        return new Response("only git-upload-pack is supported\n", {
          status: 400,
          headers: { "content-type": "text/plain; charset=utf-8" },
        });
      }
      const graph = await buildGraph(repo, false);
      if (graph === null) return new Response("repository not found\n", { status: 404 });
      const caps = "side-band-64k ofs-delta no-progress symref=HEAD:" + graph.headRef + " agent=nanoversion/0.1";
      const chunks: Uint8Array[] = [
        pktLine("# service=git-upload-pack\n"),
        textEncoder.encode("0000"),
        pktLine(graph.headSha1Hex + " HEAD\0" + caps + "\n"),
      ];
      for (const ref of graph.refs) {
        chunks.push(pktLine(ref.gitSha1Hex + " " + ref.gitRef + "\n"));
      }
      chunks.push(textEncoder.encode("0000"));
      const body = concatBytes(chunks);
      return new Response(request.method === "HEAD" ? null : body, {
        status: 200,
        headers: {
          "content-type": "application/x-git-upload-pack-advertisement",
          "cache-control": "no-cache",
        },
      });
    }
    if (rest === "git-upload-pack") {
      if (request.method !== "POST") {
        return new Response("method not allowed\n", { status: 405, headers: { allow: "POST" } });
      }
      const reqBytes = await readRequestBytes(request);
      const { wants, caps } = parseUploadPackRequest(reqBytes);
      if (wants.length === 0) {
        return new Response("0008NAK\n", {
          status: 200,
          headers: {
            "content-type": "application/x-git-upload-pack-result",
            "cache-control": "no-cache",
          },
        });
      }
      const graph = await buildGraph(repo, true);
      if (graph === null) return new Response("repository not found\n", { status: 404 });
      for (const want of wants) {
        if (!graph.gitCommitToNv.has(want)) {
          return new Response("unknown want " + want + "\n", { status: 400 });
        }
      }
      const objects = collectWantedObjects(graph, wants);
      const pack = await buildPack(objects);
      const responseBody = buildSideBandResponse(pack, caps);
      return new Response(responseBody, {
        status: 200,
        headers: {
          "content-type": "application/x-git-upload-pack-result",
          "cache-control": "no-cache",
        },
      });
    }
    return new Response("not found\n", { status: 404 });
  } catch (error) {
    if (error instanceof ApiError) {
      return new Response(error.message + "\n", { status: error.status });
    }
    return new Response(String(error instanceof Error ? error.message : error) + "\n", { status: 500 });
  }
}
