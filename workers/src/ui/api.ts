import { HUB_LIST_PAGE_MAX, HUB_REPOS_MAX, type HubPage, type HubSnapshot, type RepoRecord } from "./hub";
import { BINARY_TYPE } from "../codec";
import { type ChangesetJson, type EntryJson, type FileKind, type WriteEditInput, decodeBlame, decodeBool, decodeChangeset, decodeHash, decodeHashes, decodeLand, decodeOptionHash, decodeRefs, decodeTree, decodeWriteResult, encodeCas, encodeMergeRequest, encodeWriteRequest } from "./wire";

export interface UiEnv {
  REPOS: DurableObjectNamespace<import("../repo").RepoObject>;
  OBJECTS: R2Bucket;
  HUB?: DurableObjectNamespace;
  LANES?: string;
}

export type Inner = (request: Request) => Promise<Response>;

export const HUB_NAME = "hub";
export const REPO_NAME = /^[a-z0-9][a-z0-9_-]{0,62}$/;
export const HEX = /^[0-9a-f]{64}$/;
const IMMUTABLE = "public, max-age=31536000, immutable";
const FRESH = "no-store";
const LOG_LIMIT_MAX = 100;
const LOG_LIMIT_DEFAULT = 30;
const HISTORY_LIMIT_MAX = 200;
const DIFF_FILES_MAX = 300;
const PATHS_MAX = 5000;
const R2_LIST_TTL_MS = 15_000;
const R2_LIST_STALE_MS = 5 * 60_000;
const R2_LIST_REFRESH_MS = 20_000;
const PATHS_DEFAULT = 2000;
const BLAME_CHANGESETS_MAX = 256;
export const BLAME_LINES_MAX = 2000;
export const SUMMARY_PATHS_MAX = 6;
const MEMO_BYTES_MAX = 48 * 1024 * 1024;
const MEMO_ENTRY_OVERHEAD = 96;
const FETCH_PARALLEL_MAX = 16;
const R2_LIST_REPOS_MAX = 1000;
export const HUB_CACHE_TTL_MS = 2000;
export const HUB_STALE_MS = 30_000;
const LADDER_STEP_CHANGESETS = 64;
const BLAME_WARM_CHANGESETS_MAX = 1000;
const BLAME_WARM_STEP = 32;
const HISTORY_FALLBACK_CHUNK = 32;
const LADDER_PROBES_MAX = 4096;
const ROUNDS_FULL = /rounds_max/;
const LOG_EDGE_STEPS_MAX = 8;
const EDGE_PROTO_TARGET = /^\/v1\/(history|blame)\/[0-9a-f]{64}\//;
const WRITE_JSON_BYTES_MAX = 16 * 1024 * 1024;
const WRITE_FILES_MAX = 4096;
const textEncoder = new TextEncoder();

export interface Summary {
  id: string;
  parents: string[];
  author: string;
  message: string;
  time: number;
  files: number;
  paths: { path: string; op: string }[];
}

export interface DiffFile {
  path: string;
  status: "added" | "modified" | "deleted" | "mode";
  kind: FileKind;
  oldBlob: string | null;
  oldBytes: number;
  newBlob: string | null;
  newBytes: number;
}

export interface DiffResult {
  changeset: Summary;
  files: DiffFile[];
  truncated: number;
}

export type Located =
  | { path: string; kind: "dir"; hash: string; root: string; entries: EntryJson[] }
  | { path: string; kind: FileKind; hash: string; bytes: number; root: string };

export interface LogResult {
  entries: Summary[];
  next: string | null;
}

export interface BlameResult {
  ranges: { start: number; end: number; id: string }[];
  changesets: Record<string, Summary>;
}

export interface RepoPresence {
  exists: boolean;
  hub: RepoRecord | null;
}

export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

interface HubCacheEntry {
  snapshot: HubSnapshot;
  byName: Map<string, RepoRecord>;
  atMs: number;
}

interface MemoEntry {
  value: unknown;
  size: number;
}

const memo = new Map<string, MemoEntry>();
let memoBytes = 0;
let hubCache: HubCacheEntry | null = null;
let hubInflight: Promise<HubCacheEntry> | null = null;

function recall<T>(key: string): T | undefined {
  const entry = memo.get(key);
  if (entry === undefined) return undefined;
  memo.delete(key);
  memo.set(key, entry);
  return entry.value as T;
}

function remember<T>(key: string, value: T, bytes: number): T {
  const size = bytes + key.length * 2 + MEMO_ENTRY_OVERHEAD;
  const old = memo.get(key);
  if (old !== undefined) {
    memoBytes -= old.size;
    memo.delete(key);
  }
  if (size > MEMO_BYTES_MAX / 4) return value;
  while (memoBytes + size > MEMO_BYTES_MAX) {
    const oldest = memo.entries().next().value as [string, MemoEntry];
    memo.delete(oldest[0]);
    memoBytes -= oldest[1].size;
  }
  memo.set(key, { value, size });
  memoBytes += size;
  return value;
}

export function summarize(changeset: ChangesetJson): Summary {
  return {
    id: changeset.id,
    parents: changeset.parents,
    author: changeset.author,
    message: changeset.message,
    time: changeset.time,
    files: changeset.changes.length,
    paths: changeset.changes.slice(0, SUMMARY_PATHS_MAX).map((change) => ({ path: change.path, op: change.op })),
  };
}

export function pathTarget(path: string): string {
  return path.split("/").map(encodeURIComponent).join("/");
}

export async function parallel<T, R>(items: T[], limit: number, work: (item: T) => Promise<R>): Promise<R[]> {
  const out: R[] = new Array(items.length);
  let next = 0;
  const lanes = Array.from({ length: Math.min(limit, items.length) }, async () => {
    while (next < items.length) {
      const index = next++;
      out[index] = await work(items[index]);
    }
  });
  await Promise.all(lanes);
  return out;
}

export class Repo {
  constructor(
    readonly name: string,
    readonly origin: string,
    private inner: Inner,
    private authorization: string | null,
  ) {}

  get shared(): boolean {
    return this.authorization === null;
  }

  async proto(target: string): Promise<Uint8Array> {
    if (!this.shared || !EDGE_PROTO_TARGET.test(target)) return this.fetchProto(target);
    const memoKey = this.name + "/p" + target;
    const held = recall<Uint8Array>(memoKey);
    if (held) return held;
    const edgeKey = new Request(this.origin + "/__nv_proto/" + this.name + target);
    const hit = await caches.default.match(edgeKey).catch(() => undefined);
    if (hit) {
      const stored = new Uint8Array(await hit.arrayBuffer());
      return remember(memoKey, stored, stored.length);
    }
    const bytes = await this.fetchProto(target);
    await caches.default.put(edgeKey, new Response(bytes, { headers: { "cache-control": IMMUTABLE } })).catch(() => undefined);
    return remember(memoKey, bytes, bytes.length);
  }

  private async fetchProto(target: string): Promise<Uint8Array> {
    const headers: Record<string, string> = this.authorization === null ? {} : { authorization: this.authorization };
    const response = await this.inner(new Request(this.origin + "/" + this.name + target, { headers }));
    const bytes = new Uint8Array(await response.arrayBuffer());
    if (response.status !== 200) {
      const message = new TextDecoder().decode(bytes.subarray(0, 512)).replace(/[\x00-\x1f\x7f-\x9f\ufffd]+/g, " ").trim();
      throw new ApiError(response.status === 404 ? 404 : 502, message || "status " + response.status);
    }
    return bytes;
  }

  async postProto(target: string, body: Uint8Array): Promise<Uint8Array> {
    const headers: Record<string, string> = { "content-type": BINARY_TYPE };
    if (this.authorization !== null) headers.authorization = this.authorization;
    const response = await this.inner(new Request(this.origin + "/" + this.name + target, { method: "POST", headers, body }));
    const bytes = new Uint8Array(await response.arrayBuffer());
    if (response.status !== 200) {
      const message = new TextDecoder().decode(bytes.subarray(0, 512)).replace(/[\x00-\x1f\x7f-\x9f\ufffd]+/g, " ").trim();
      const status = response.status >= 400 && response.status < 600 ? response.status : 502;
      throw new ApiError(status, message || "status " + response.status);
    }
    return bytes;
  }

  private probes = 0;

  async ladder<T>(id: string, probe: (changeset: string) => Promise<T>, step = LADDER_STEP_CHANGESETS): Promise<T> {
    try {
      return await probe(id);
    } catch (error) {
      if (!(error instanceof ApiError) || !ROUNDS_FULL.test(error.message) || ++this.probes > LADDER_PROBES_MAX) throw error;
    }
    const chain: string[] = [];
    let cursor = id;
    while (chain.length < step) {
      const parent = (await this.changeset(cursor)).parents[0];
      if (parent === undefined) break;
      chain.push(parent);
      cursor = parent;
    }
    if (chain.length === 0) return probe(id);
    await this.ladder(chain[chain.length - 1], probe, step);
    try {
      return await probe(id);
    } catch (error) {
      if (!(error instanceof ApiError) || !ROUNDS_FULL.test(error.message) || chain.length < 2 || ++this.probes > LADDER_PROBES_MAX) throw error;
    }
    const mid = Math.floor(chain.length / 2);
    await this.ladder(chain[mid], probe, Math.max(1, mid));
    return this.ladder(id, probe, Math.max(1, mid));
  }

  async ref(name: string): Promise<string | null> {
    return decodeOptionHash(await this.proto("/v1/ref/" + encodeURIComponent(name)));
  }

  async refs(): Promise<{ name: string; id: string }[]> {
    return decodeRefs(await this.proto("/v1/refs")).filter((ref) => !ref.name.startsWith("nv/"));
  }

  async blob(hash: string): Promise<Uint8Array> {
    return this.proto("/v1/object/blob/" + hash);
  }

  async changeset(id: string): Promise<ChangesetJson> {
    const key = this.name + "/c/" + id;
    const held = recall<ChangesetJson>(key);
    if (held) return held;
    const bytes = await this.proto("/v1/object/changeset/" + id);
    if (bytes.length === 0) throw new ApiError(404, "no changeset " + id);
    return remember(key, decodeChangeset(id, bytes), bytes.length);
  }

  async rootTree(id: string): Promise<string> {
    const key = this.name + "/r/" + id;
    const held = recall<string>(key);
    if (held) return held;
    const root = await this.ladder(id, async (changeset) => decodeHash(await this.proto("/v1/root-tree/" + changeset)));
    return remember(key, root, root.length);
  }

  async tree(hash: string): Promise<EntryJson[]> {
    const key = this.name + "/t/" + hash;
    const held = recall<EntryJson[]>(key);
    if (held) return held;
    const bytes = await this.proto("/v1/object/tree/" + hash);
    return remember(key, decodeTree(bytes), bytes.length);
  }

  async lookup(root: string, path: string): Promise<EntryJson | null> {
    let entry: EntryJson = { name: "", kind: "dir", hash: root, bytes: 0 };
    if (path === "") return entry;
    for (const part of path.split("/")) {
      if (entry.kind !== "dir") return null;
      const found = (await this.tree(entry.hash)).find((candidate) => candidate.name === part);
      if (!found) return null;
      entry = found;
    }
    return entry;
  }
}

function json(value: unknown, cache: string, status = 200): Response {
  return new Response(JSON.stringify(value), {
    status,
    headers: { "content-type": "application/json; charset=utf-8", "cache-control": cache, "access-control-allow-origin": "*" },
  });
}

function hex(text: string | undefined): string {
  if (text === undefined || !HEX.test(text)) throw new ApiError(400, "want a 64-hex changeset or object id");
  return text;
}

function limitOf(url: URL, fallback: number, max: number): number {
  const value = Number(url.searchParams.get("limit") ?? fallback);
  if (!Number.isInteger(value) || value < 1) throw new ApiError(400, "limit");
  return Math.min(value, max);
}

export async function handleUi(request: Request, env: UiEnv, context: ExecutionContext, inner: Inner): Promise<Response> {
  if (request.method === "OPTIONS") {
    return new Response(null, {
      status: 204,
      headers: {
        "access-control-allow-origin": "*",
        "access-control-allow-methods": "GET, POST, OPTIONS",
        "access-control-allow-headers": "content-type, authorization",
        "access-control-max-age": "86400",
      },
    });
  }
  const url = new URL(request.url);
  const parts = url.pathname.split("/").slice(2);
  try {
    if (parts[0] === "repos" && parts.length === 1) return await repos(env, url, context);
    if (parts[0] === "live" && parts.length === 1) {
      if (!env.HUB) return json({ error: "no hub binding" }, FRESH, 501);
      return env.HUB.get(env.HUB.idFromName(HUB_NAME)).fetch(new Request(url.origin + "/hub/live", request));
    }
    if (parts[0] !== "r" || parts.length < 3 || !REPO_NAME.test(parts[1])) throw new ApiError(404, "no route");
    const repo = new Repo(parts[1], url.origin, inner, request.headers.get("authorization"));
    const endpoint = parts[2];
    const rest = parts.slice(3).map(decodeURIComponent);
    if (endpoint === "live") {
      const stub = env.REPOS.get(env.REPOS.idFromName(repo.name));
      return stub.fetch(new Request(url.origin + "/" + repo.name + "/v1/ui/live", request));
    }
    if (endpoint === "refs") return json({ refs: decodeRefs(await repo.proto("/v1/refs")) }, FRESH);
    if (endpoint === "ref") {
      const name = rest.join("/");
      if (request.method === "POST") return await setRefJson(request, repo, name);
      if (request.method !== "GET") throw new ApiError(405, "GET or POST only");
      return json({ name, id: decodeOptionHash(await repo.proto("/v1/ref/" + encodeURIComponent(name))) }, FRESH);
    }
    if (request.method === "POST" && endpoint === "write" && rest.length === 0) return await writeJson(request, repo);
    if (request.method === "POST" && endpoint === "merge" && rest.length === 0) return await mergeJson(request, repo);
    if (request.method !== "GET") throw new ApiError(405, "GET only");
    if (endpoint === "raw") return await raw(request, context, repo, hex(rest[0]), rest.slice(1).join("/"));
    return await immutable(request, context, () => cached(repo, endpoint, rest, url));
  } catch (error) {
    const status = error instanceof ApiError ? error.status : 500;
    return json({ error: String(error instanceof Error ? error.message : error) }, FRESH, status);
  }
}

async function immutable(request: Request, context: ExecutionContext, compute: () => Promise<unknown>): Promise<Response> {
  const edge = caches.default;
  const hit = await edge.match(request.url);
  if (hit) return hit;
  const response = json(await compute(), IMMUTABLE);
  context.waitUntil(edge.put(request.url, response.clone()));
  return response;
}

async function cached(repo: Repo, endpoint: string, rest: string[], url: URL): Promise<unknown> {
  if (endpoint === "changeset") {
    const id = hex(rest[0]);
    const [changeset, root] = await Promise.all([repo.changeset(id), repo.rootTree(id)]);
    return { ...changeset, root };
  }
  if (endpoint === "log") return logData(repo, hex(rest[0]), limitOf(url, LOG_LIMIT_DEFAULT, LOG_LIMIT_MAX));
  if (endpoint === "tree") return { entries: await repo.tree(hex(rest[0])) };
  if (endpoint === "entry") return entryData(repo, hex(rest[0]), rest.slice(1).join("/"));
  if (endpoint === "paths") return paths(repo, hex(rest[0]), limitOf(url, PATHS_DEFAULT, PATHS_MAX));
  if (endpoint === "diff") {
    const { changeset, files, truncated } = await diffData(repo, hex(rest[0]));
    return { changeset, files, truncated };
  }
  if (endpoint === "blame") return blameData(repo, hex(rest[0]), rest.slice(1).join("/"));
  if (endpoint === "history") return historyData(repo, hex(rest[0]), rest.slice(1).join("/"), limitOf(url, LOG_LIMIT_DEFAULT, HISTORY_LIMIT_MAX));
  throw new ApiError(404, "no endpoint " + endpoint);
}

function logEdgeKey(repo: Repo, id: string, limit: number): Request {
  return new Request(repo.origin + "/__nv_log/" + repo.name + "/" + id + "?limit=" + limit);
}

async function cachedLog(repo: Repo, id: string, limit: number): Promise<LogResult | null> {
  const hit = await caches.default.match(logEdgeKey(repo, id, limit)).catch(() => undefined);
  return hit ? ((await hit.json()) as LogResult) : null;
}

function spliceLog(head: Summary[], tail: LogResult, limit: number): LogResult {
  const entries = head.concat(tail.entries).slice(0, limit);
  if (entries.length < limit) return { entries, next: tail.next };
  return { entries, next: entries[entries.length - 1].parents[0] ?? null };
}

export async function logData(repo: Repo, id: string, limit: number): Promise<LogResult> {
  if (!repo.shared) return walkLog(repo, id, limit, []);
  const head: Summary[] = [];
  let cursor: string | null = id;
  let result: LogResult | null = null;
  while (cursor !== null && head.length < LOG_EDGE_STEPS_MAX) {
    const [hit, changeset]: [LogResult | null, ChangesetJson] = await Promise.all([cachedLog(repo, cursor, limit), repo.changeset(cursor)]);
    if (hit !== null) {
      result = spliceLog(head, hit, limit);
      break;
    }
    head.push(summarize(changeset));
    cursor = changeset.parents[0] ?? null;
  }
  result ??= await walkLog(repo, cursor, limit, head);
  if (head.length > 0) {
    const body = JSON.stringify(result);
    await caches.default
      .put(logEdgeKey(repo, id, limit), new Response(body, { headers: { "content-type": "application/json", "cache-control": IMMUTABLE } }))
      .catch(() => undefined);
  }
  return result;
}

async function walkLog(repo: Repo, start: string | null, limit: number, entries: Summary[]): Promise<LogResult> {
  let cursor: string | null = start;
  while (cursor !== null && entries.length < limit) {
    const changeset: ChangesetJson = await repo.changeset(cursor);
    entries.push(summarize(changeset));
    cursor = changeset.parents[0] ?? null;
  }
  return { entries, next: cursor };
}

export async function entryData(repo: Repo, id: string, path: string): Promise<Located> {
  const root = await repo.rootTree(id);
  const found = await repo.lookup(root, path);
  if (!found) throw new ApiError(404, "no path " + path);
  if (found.kind === "dir") return { path, kind: "dir", hash: found.hash, root, entries: await repo.tree(found.hash) };
  return { path, kind: found.kind, hash: found.hash, bytes: found.bytes, root };
}

async function paths(repo: Repo, tree: string, max: number): Promise<unknown> {
  const out: string[] = [];
  const partial: string[] = [];
  let level: { prefix: string; hash: string }[] = [{ prefix: "", hash: tree }];
  while (level.length > 0 && out.length < max) {
    const next: { prefix: string; hash: string }[] = [];
    let taken = 0;
    while (taken < level.length && out.length < max) {
      const batch = level.slice(taken, taken + FETCH_PARALLEL_MAX);
      taken += batch.length;
      const trees = await parallel(batch, FETCH_PARALLEL_MAX, (dir) => repo.tree(dir.hash));
      batch.forEach((dir, index) => {
        for (const item of trees[index]) {
          const path = dir.prefix + item.name;
          if (item.kind === "dir") {
            if (out.length < max) {
              out.push(path + "/");
              if (next.length < max) next.push({ prefix: path + "/", hash: item.hash });
            } else if (partial.length < max) partial.push(path + "/");
          } else if (out.length < max) {
            out.push(path);
          }
        }
      });
    }
    for (const dir of level.slice(taken)) if (partial.length < max) partial.push(dir.prefix);
    if (out.length >= max) {
      for (const dir of next) if (partial.length < max) partial.push(dir.prefix);
      break;
    }
    level = next;
  }
  return { paths: out, partial };
}

export async function diffData(repo: Repo, id: string): Promise<DiffResult> {
  const changeset = await repo.changeset(id);
  const parent = changeset.parents[0] ?? null;
  const parentRoot = parent === null ? null : await repo.rootTree(parent);
  const shown = changeset.changes.slice(0, DIFF_FILES_MAX);
  const files: DiffFile[] = await parallel(shown, FETCH_PARALLEL_MAX, async (change) => {
    const old = parentRoot === null ? null : await repo.lookup(parentRoot, change.path);
    const oldFile = old !== null && old.kind !== "dir" ? old : null;
    const status = change.op === "delete" ? "deleted" : oldFile === null ? "added" : oldFile.hash === change.blob ? "mode" : "modified";
    return {
      path: change.path,
      status,
      kind: (change.kind ?? (oldFile?.kind ?? "file")) as FileKind,
      oldBlob: oldFile?.hash ?? null,
      oldBytes: oldFile?.bytes ?? 0,
      newBlob: change.blob ?? null,
      newBytes: change.bytes ?? 0,
    };
  });
  return { changeset: summarize(changeset), files, truncated: changeset.changes.length - shown.length };
}

async function summaries(repo: Repo, ids: string[]): Promise<Record<string, Summary>> {
  const unique = [...new Set(ids)];
  const found = await parallel(unique, FETCH_PARALLEL_MAX, (id) => repo.changeset(id));
  return Object.fromEntries(found.map((changeset) => [changeset.id, summarize(changeset)]));
}

async function historyIds(repo: Repo, id: string, path: string, limit: number): Promise<string[]> {
  const target = (changeset: string, count: number) => "/v1/history/" + changeset + "/" + pathTarget(path) + "?limit=" + count;
  try {
    return decodeHashes(await repo.proto(target(id, limit)));
  } catch (error) {
    if (!(error instanceof ApiError) || !ROUNDS_FULL.test(error.message)) throw error;
  }
  await repo.ladder(id, async (changeset) => repo.proto(target(changeset, 1)));
  try {
    return decodeHashes(await repo.proto(target(id, limit)));
  } catch (error) {
    if (!(error instanceof ApiError) || !ROUNDS_FULL.test(error.message)) throw error;
  }
  const out: string[] = [];
  let cursor: string | undefined = id;
  while (cursor !== undefined && out.length < limit) {
    const at: string = cursor;
    const want = Math.min(HISTORY_FALLBACK_CHUNK, limit - out.length);
    const batch = await repo.ladder(at, async (changeset) => decodeHashes(await repo.proto(target(changeset, want))));
    if (batch.length === 0) break;
    out.push(...batch);
    cursor = (await repo.changeset(batch[batch.length - 1])).parents[0];
  }
  return out;
}

async function blameRanges(repo: Repo, id: string, path: string): Promise<{ start: number; end: number; id: string }[]> {
  const target = (changeset: string) => "/v1/blame/" + changeset + "/" + pathTarget(path);
  try {
    return decodeBlame(await repo.proto(target(id)), BLAME_LINES_MAX);
  } catch (error) {
    if (!(error instanceof ApiError) || !ROUNDS_FULL.test(error.message)) throw error;
  }
  const changes = await historyIds(repo, id, path, BLAME_WARM_CHANGESETS_MAX);
  let lastBytes: Uint8Array | null = null;
  let lastId = "";
  let index = changes.length - 1;
  while (index >= 0) {
    const checkpoint = changes[index];
    try {
      lastBytes = await repo.proto(target(checkpoint));
      lastId = checkpoint;
      if (index === 0) break;
      index = Math.max(0, index - BLAME_WARM_STEP);
    } catch (error) {
      if (!(error instanceof ApiError) || !ROUNDS_FULL.test(error.message)) throw error;
      if (index + BLAME_WARM_STEP >= changes.length) break;
      let step = Math.floor(BLAME_WARM_STEP / 2);
      let cursor = Math.min(changes.length - 1, index + BLAME_WARM_STEP - step);
      while (cursor >= index) {
        try {
          lastBytes = await repo.proto(target(changes[cursor]));
          lastId = changes[cursor];
          if (cursor === index) break;
          cursor = Math.max(index, cursor - Math.max(1, step));
        } catch (inner) {
          if (!(inner instanceof ApiError) || !ROUNDS_FULL.test(inner.message) || step <= 1) throw inner;
          step = Math.floor(step / 2);
          cursor = Math.min(changes.length - 1, cursor + step);
        }
      }
      if (index === 0) break;
      index = Math.max(0, index - BLAME_WARM_STEP);
    }
  }
  if (lastBytes !== null && lastId === id) return decodeBlame(lastBytes, BLAME_LINES_MAX);
  return decodeBlame(await repo.proto(target(id)), BLAME_LINES_MAX);
}

export async function blameData(repo: Repo, id: string, path: string): Promise<BlameResult> {
  if (path === "") throw new ApiError(400, "blame wants a path");
  const ranges = await blameRanges(repo, id, path);
  const ids = [...new Set(ranges.map((range) => range.id))].slice(0, BLAME_CHANGESETS_MAX);
  return { ranges, changesets: await summaries(repo, ids) };
}

export async function historyData(repo: Repo, id: string, path: string, limit: number): Promise<LogResult> {
  if (path === "") return logData(repo, id, limit);
  const ids = await historyIds(repo, id, path, limit);
  const found = await summaries(repo, ids);
  return { entries: ids.map((hash) => found[hash]), next: null };
}

const RAW_TYPES: Record<string, string> = {
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
  avif: "image/avif",
  ico: "image/x-icon",
  svg: "image/svg+xml",
};

async function raw(request: Request, context: ExecutionContext, repo: Repo, id: string, path: string): Promise<Response> {
  const edge = caches.default;
  const hit = await edge.match(request.url);
  if (hit) return hit;
  const found = await repo.lookup(await repo.rootTree(id), path);
  if (!found || found.kind === "dir") throw new ApiError(404, "no file " + path);
  const body = await repo.proto("/v1/object/blob/" + found.hash);
  const extension = path.split(".").pop()?.toLowerCase() ?? "";
  const response = new Response(body, {
    headers: {
      "content-type": RAW_TYPES[extension] ?? "text/plain; charset=utf-8",
      "cache-control": IMMUTABLE,
      "x-content-type-options": "nosniff",
      "content-security-policy": "default-src 'none'; img-src 'self' data:; style-src 'unsafe-inline'; sandbox",
    },
  });
  context.waitUntil(edge.put(request.url, response.clone()));
  return response;
}

interface Waiter {
  waitUntil(promise: Promise<unknown>): void;
}

let r2Listed: { at: number; prefixes: string[] } | null = null;
let r2Refresh: { startedAt: number; pending: Promise<string[]> } | null = null;

function refreshR2Prefixes(env: UiEnv): Promise<string[]> {
  if (r2Refresh !== null && Date.now() - r2Refresh.startedAt < R2_LIST_REFRESH_MS) return r2Refresh.pending;
  const pending: Promise<string[]> = env.OBJECTS.list({ delimiter: "/", limit: R2_LIST_REPOS_MAX })
    .then((objects) => {
      r2Listed = { at: Date.now(), prefixes: objects.delimitedPrefixes };
      return objects.delimitedPrefixes;
    })
    .catch(() => r2Listed?.prefixes ?? [])
    .finally(() => {
      if (r2Refresh?.pending === pending) r2Refresh = null;
    });
  r2Refresh = { startedAt: Date.now(), pending };
  return pending;
}

function r2RepoPrefixes(env: UiEnv, waiter?: Waiter): string[] | Promise<string[]> {
  const age = r2Listed === null ? Infinity : Date.now() - r2Listed.at;
  if (r2Listed !== null && age < R2_LIST_TTL_MS) return r2Listed.prefixes;
  const refreshing = refreshR2Prefixes(env);
  if (r2Listed !== null && age < R2_LIST_STALE_MS && waiter !== undefined) {
    waiter.waitUntil(refreshing);
    return r2Listed.prefixes;
  }
  return refreshing;
}

async function fetchHubSnapshot(env: UiEnv, waiter?: Waiter): Promise<HubCacheEntry> {
  const prefixesPending = r2RepoPrefixes(env, waiter);
  const hubData = await (env.HUB
    ? env.HUB.get(env.HUB.idFromName(HUB_NAME))
        .fetch("https://hub/hub/live")
        .then(async (response) => (response.ok ? ((await response.json()) as HubSnapshot) : null))
        .catch(() => null)
    : Promise.resolve(null));
  const listed = new Map<string, RepoRecord>();
  let feed: HubSnapshot["feed"] = [];
  let now = Date.now();
  let repoCount = 0;
  let landsTotal = 0;
  let complete = true;
  if (hubData !== null) {
    repoCount = hubData.repoCount ?? hubData.repos?.length ?? 0;
    landsTotal = hubData.landsTotal ?? 0;
    complete = repoCount <= (hubData.repos?.length ?? 0);
    for (const repo of hubData.repos ?? []) listed.set(repo.name, repo);
    feed = hubData.feed ?? [];
    now = hubData.now ?? now;
  }
  if (complete) {
    for (const prefix of await prefixesPending) {
      const name = prefix.replace(/\/$/, "");
      if (REPO_NAME.test(name) && !listed.has(name)) {
        listed.set(name, { name, heads: {}, lands: 0, updated: 0, last: null, rates: [] });
      }
    }
    repoCount = listed.size;
  }
  const sorted = [...listed.values()].sort((left, right) => right.updated - left.updated || left.name.localeCompare(right.name));
  const reposList = sorted.slice(0, HUB_REPOS_MAX);
  const entry: HubCacheEntry = { snapshot: { type: "hello", repos: reposList, repoCount, landsTotal, feed, now }, byName: listed, atMs: Date.now() };
  hubCache = entry;
  return entry;
}

function refreshHubSnapshot(env: UiEnv, waiter?: Waiter): Promise<HubCacheEntry> {
  if (hubInflight !== null) return hubInflight;
  hubInflight = fetchHubSnapshot(env, waiter).finally(() => {
    hubInflight = null;
  });
  return hubInflight;
}

export async function hubSnapshot(env: UiEnv, maxAgeMs = 0, waiter?: Waiter, staleMs = 0): Promise<HubSnapshot> {
  if (hubCache !== null && maxAgeMs > 0) {
    const age = Date.now() - hubCache.atMs;
    if (age <= maxAgeMs) return hubCache.snapshot;
    if (age <= staleMs && waiter !== undefined) {
      waiter.waitUntil(refreshHubSnapshot(env, waiter).catch(() => undefined));
      return hubCache.snapshot;
    }
  }
  return (await refreshHubSnapshot(env, waiter)).snapshot;
}

export async function lookupRepoPresence(env: UiEnv, repoName: string): Promise<RepoPresence> {
  if (hubCache !== null && Date.now() - hubCache.atMs <= HUB_CACHE_TTL_MS) {
    const cached = hubCache.byName.get(repoName);
    if (cached !== undefined) return { exists: true, hub: cached };
  }
  if (!env.HUB) return { exists: true, hub: null };
  const [hubRecord, hasR2] = await Promise.all([
    env.HUB.get(env.HUB.idFromName(HUB_NAME))
      .fetch("https://hub/hub/repo/" + encodeURIComponent(repoName))
      .then(async (response) => {
        if (response.ok) return (await response.json()) as RepoRecord;
        await response.body?.cancel();
        return null;
      })
      .catch(() => null),
    env.OBJECTS.list({ prefix: repoName + "/", limit: 1 })
      .then((listed) => listed.objects.length > 0 || listed.delimitedPrefixes.length > 0)
      .catch(() => false),
  ]);
  if (hubRecord !== null) {
    if (hubCache !== null) hubCache.byName.set(repoName, hubRecord);
    return { exists: true, hub: hubRecord };
  }
  return { exists: hasR2, hub: null };
}

async function repos(env: UiEnv, url: URL, waiter: Waiter): Promise<Response> {
  const limit = Math.min(HUB_LIST_PAGE_MAX, Math.max(1, Math.trunc(Number(url.searchParams.get("limit"))) || HUB_LIST_PAGE_MAX));
  const after = url.searchParams.get("after");
  const query = "limit=" + limit + (after === null ? "" : "&after=" + encodeURIComponent(after));
  const prefixesPending = after === null ? r2RepoPrefixes(env, waiter) : null;
  const hubPage = await (env.HUB
    ? env.HUB.get(env.HUB.idFromName(HUB_NAME))
        .fetch("https://hub/hub/list?" + query)
        .then(async (response) => (response.ok ? ((await response.json()) as HubPage) : null))
        .catch(() => null)
    : Promise.resolve(null));
  const listed = new Map<string, RepoRecord>();
  for (const repo of hubPage?.repos ?? []) listed.set(repo.name, repo);
  if (prefixesPending !== null && hubPage?.next === undefined) {
    for (const prefix of await prefixesPending) {
      const name = prefix.replace(/\/$/, "");
      if (REPO_NAME.test(name) && !listed.has(name)) listed.set(name, { name, heads: {}, lands: 0, updated: 0, last: null, rates: [] });
    }
  }
  const sorted = [...listed.values()].sort((left, right) => right.updated - left.updated || left.name.localeCompare(right.name));
  return json(hubPage?.next === undefined ? { repos: sorted } : { repos: sorted, next: hubPage.next }, FRESH);
}

async function readJsonBody(request: Request): Promise<Record<string, unknown>> {
  const raw = new Uint8Array(await request.arrayBuffer());
  if (raw.byteLength > WRITE_JSON_BYTES_MAX) throw new ApiError(413, "request body exceeds limit");
  let parsed: unknown;
  try {
    parsed = JSON.parse(new TextDecoder("utf-8").decode(raw));
  } catch {
    throw new ApiError(400, "invalid json body");
  }
  if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) throw new ApiError(400, "want a json object");
  return parsed as Record<string, unknown>;
}

function decodeBase64(encoded: string): Uint8Array {
  let binary: string;
  try {
    binary = atob(encoded);
  } catch {
    throw new ApiError(400, "invalid base64 content");
  }
  const bytes = new Uint8Array(binary.length);
  for (let index = 0; index < binary.length; index++) bytes[index] = binary.charCodeAt(index);
  return bytes;
}

function parseKind(value: unknown): FileKind {
  if (value === undefined || value === "file") return "file";
  if (value === "exec" || value === "link") return value;
  throw new ApiError(400, "file kind must be file, exec or link");
}

function parseEdits(raw: unknown): WriteEditInput[] {
  if (!Array.isArray(raw)) throw new ApiError(400, "files must be an array");
  if (raw.length > WRITE_FILES_MAX) throw new ApiError(413, "too many files in one write");
  return raw.map((item) => {
    if (item === null || typeof item !== "object" || Array.isArray(item)) throw new ApiError(400, "file entry must be an object");
    const entry = item as Record<string, unknown>;
    const path = entry.path;
    if (typeof path !== "string" || path.length === 0) throw new ApiError(400, "file path must be a non-empty string");
    if (entry.delete === true) return { path, content: null };
    const kind = parseKind(entry.kind);
    if (typeof entry.text === "string") return { path, content: { kind, bytes: textEncoder.encode(entry.text) } };
    if (typeof entry.base64 === "string") return { path, content: { kind, bytes: decodeBase64(entry.base64) } };
    throw new ApiError(400, "file " + path + " needs text, base64 or delete: true");
  });
}

async function resolveRev(repo: Repo, value: string, label: string): Promise<string> {
  if (HEX.test(value)) return value;
  const resolved = await repo.ref(value);
  if (resolved === null) throw new ApiError(404, label + " ref " + value + " not found");
  return resolved;
}

async function writeJson(request: Request, repo: Repo): Promise<Response> {
  const body = await readJsonBody(request);
  const message = body.message;
  if (typeof message !== "string" || message.trim().length === 0) throw new ApiError(400, "message must be a non-empty string");
  const author = typeof body.author === "string" && body.author.trim().length > 0 ? body.author.trim() : "agent";
  const timeMs = typeof body.time === "number" && Number.isFinite(body.time) && body.time >= 0 ? Math.trunc(body.time) : Date.now();
  let land: string | null;
  if (body.ref === undefined) land = "main";
  else if (body.ref === null) land = null;
  else if (typeof body.ref === "string" && body.ref.length > 0) land = body.ref;
  else throw new ApiError(400, "ref must be a non-empty string or null");
  const base = body.base === undefined ? null : typeof body.base === "string" && body.base.length > 0 ? body.base : null;
  if (body.base !== undefined && base === null) throw new ApiError(400, "base must be a non-empty ref name");
  let parent: string | null;
  if (body.parent === null) {
    parent = null;
  } else if (typeof body.parent === "string") {
    parent = hex(body.parent);
  } else if (body.parent === undefined) {
    const current = land === null ? null : await repo.ref(land);
    if (current !== null) parent = current;
    else if (base !== null) parent = await resolveRev(repo, base, "base");
    else parent = null;
  } else {
    throw new ApiError(400, "parent must be a 64-hex hash or null");
  }
  const edits = parseEdits(body.files);
  const encoded = encodeWriteRequest({ parent, author, message, timeMs, edits, land });
  const answered = await repo.postProto("/v1/write", encoded);
  const result = decodeWriteResult(answered);
  const id = result.landed?.id ?? result.changeset;
  return json({ repo: repo.name, ref: land, changeset: id, landed: result.landed, url: repo.origin + "/" + repo.name + "/changeset/" + id }, FRESH);
}

async function mergeJson(request: Request, repo: Repo): Promise<Response> {
  const body = await readJsonBody(request);
  if (typeof body.ours !== "string" || body.ours.length === 0) throw new ApiError(400, "ours must be a ref name or 64-hex changeset id");
  if (typeof body.theirs !== "string" || body.theirs.length === 0) throw new ApiError(400, "theirs must be a ref name or 64-hex changeset id");
  const author = typeof body.author === "string" && body.author.trim().length > 0 ? body.author.trim() : "agent";
  const message = typeof body.message === "string" && body.message.trim().length > 0 ? body.message : "merge " + body.theirs + " into " + body.ours;
  const timeMs = typeof body.time === "number" && Number.isFinite(body.time) && body.time >= 0 ? Math.trunc(body.time) : Date.now();
  let land: string | null;
  if (body.land === undefined) land = HEX.test(body.ours) ? null : body.ours;
  else if (body.land === null) land = null;
  else if (typeof body.land === "string" && body.land.length > 0) land = body.land;
  else throw new ApiError(400, "land must be a non-empty ref name or null");
  const [oursId, theirsId] = await Promise.all([resolveRev(repo, body.ours, "ours"), resolveRev(repo, body.theirs, "theirs")]);
  const merged = decodeHash(await repo.postProto("/v1/merge", encodeMergeRequest({ ours: oursId, theirs: theirsId, author, message, timeMs })));
  const landed = land === null ? null : decodeLand(await repo.postProto("/v1/land/" + encodeURIComponent(land) + "/" + merged, new Uint8Array(0)));
  const id = landed?.id ?? merged;
  return json({ repo: repo.name, ref: land, changeset: id, landed, url: repo.origin + "/" + repo.name + "/changeset/" + id }, FRESH);
}

async function setRefJson(request: Request, repo: Repo, name: string): Promise<Response> {
  if (name.length === 0) throw new ApiError(400, "ref name required");
  const body = await readJsonBody(request);
  let target: string;
  if (typeof body.target === "string") target = hex(body.target);
  else if (typeof body.from === "string" && body.from.length > 0) target = await resolveRev(repo, body.from, "from");
  else throw new ApiError(400, "want target (64-hex) or from (ref name)");
  let expected: string | null;
  if (body.expected === undefined) expected = await repo.ref(name);
  else if (body.expected === null) expected = null;
  else if (typeof body.expected === "string") expected = hex(body.expected);
  else throw new ApiError(400, "expected must be a 64-hex hash or null");
  const updated = decodeBool(await repo.postProto("/v1/ref/" + encodeURIComponent(name), encodeCas(expected, target)));
  if (!updated) return json({ error: "ref moved concurrently", updated: false }, FRESH, 409);
  return json({ repo: repo.name, name, id: target, updated: true }, FRESH);
}
