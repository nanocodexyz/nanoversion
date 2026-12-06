import { type ChangesetJson, type EntryJson, decodeBlame, decodeChangeset, decodeHash, decodeHashes, decodeOptionHash, decodeRefs, decodeTree } from "./wire";

export interface UiEnv {
  REPOS: DurableObjectNamespace<import("../repo").RepoObject>;
  OBJECTS: R2Bucket;
  HUB?: DurableObjectNamespace;
}

export type Inner = (request: Request) => Promise<Response>;

export const HUB_NAME = "hub";
const IMMUTABLE = "public, max-age=31536000, immutable";
const FRESH = "no-store";
const REPO_NAME = /^[a-z0-9][a-z0-9_-]{0,62}$/;
const HEX = /^[0-9a-f]{64}$/;
const LOG_LIMIT_MAX = 100;
const LOG_LIMIT_DEFAULT = 30;
const HISTORY_LIMIT_MAX = 200;
const DIFF_FILES_MAX = 300;
const PATHS_MAX = 5000;
const PATHS_DEFAULT = 2000;
const BLAME_CHANGESETS_MAX = 256;
const SUMMARY_PATHS_MAX = 6;
const MEMO_ENTRIES_MAX = 20000;
const FETCH_PARALLEL_MAX = 16;
const R2_LIST_REPOS_MAX = 1000;

export interface Summary {
  id: string;
  parents: string[];
  author: string;
  message: string;
  time: number;
  files: number;
  paths: { path: string; op: string }[];
}

class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

const memo = new Map<string, unknown>();

function remember<T>(key: string, value: T): T {
  if (memo.size >= MEMO_ENTRIES_MAX) memo.delete(memo.keys().next().value as string);
  memo.set(key, value);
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

async function parallel<T, R>(items: T[], limit: number, work: (item: T) => Promise<R>): Promise<R[]> {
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

class Repo {
  constructor(
    readonly name: string,
    private origin: string,
    private inner: Inner,
    private authorization: string | null,
  ) {}

  async proto(target: string): Promise<Uint8Array> {
    const headers: Record<string, string> = this.authorization === null ? {} : { authorization: this.authorization };
    const response = await this.inner(new Request(this.origin + "/" + this.name + target, { headers }));
    const bytes = new Uint8Array(await response.arrayBuffer());
    if (response.status !== 200) throw new ApiError(response.status === 404 ? 404 : 502, new TextDecoder().decode(bytes.subarray(0, 512)) || "status " + response.status);
    return bytes;
  }

  async changeset(id: string): Promise<ChangesetJson> {
    const key = this.name + "/c/" + id;
    const held = memo.get(key) as ChangesetJson | undefined;
    if (held) return held;
    const bytes = await this.proto("/v1/object/changeset/" + id);
    if (bytes.length === 0) throw new ApiError(404, "no changeset " + id);
    return remember(key, decodeChangeset(id, bytes));
  }

  async rootTree(id: string): Promise<string> {
    const key = this.name + "/r/" + id;
    const held = memo.get(key) as string | undefined;
    if (held) return held;
    return remember(key, decodeHash(await this.proto("/v1/root-tree/" + id)));
  }

  async tree(hash: string): Promise<EntryJson[]> {
    const key = this.name + "/t/" + hash;
    const held = memo.get(key) as EntryJson[] | undefined;
    if (held) return held;
    return remember(key, decodeTree(await this.proto("/v1/object/tree/" + hash)));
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
  const url = new URL(request.url);
  const parts = url.pathname.split("/").slice(2);
  try {
    if (parts[0] === "repos" && parts.length === 1) return await repos(env);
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
      return json({ name, id: decodeOptionHash(await repo.proto("/v1/ref/" + encodeURIComponent(name))) }, FRESH);
    }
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
  if (endpoint === "log") return log(repo, hex(rest[0]), limitOf(url, LOG_LIMIT_DEFAULT, LOG_LIMIT_MAX));
  if (endpoint === "tree") return { entries: await repo.tree(hex(rest[0])) };
  if (endpoint === "entry") return entry(repo, hex(rest[0]), rest.slice(1).join("/"));
  if (endpoint === "paths") return paths(repo, hex(rest[0]), limitOf(url, PATHS_DEFAULT, PATHS_MAX));
  if (endpoint === "diff") return diff(repo, hex(rest[0]));
  if (endpoint === "blame") return blame(repo, hex(rest[0]), rest.slice(1).join("/"));
  if (endpoint === "history") return history(repo, hex(rest[0]), rest.slice(1).join("/"), limitOf(url, LOG_LIMIT_DEFAULT, HISTORY_LIMIT_MAX));
  throw new ApiError(404, "no endpoint " + endpoint);
}

async function log(repo: Repo, id: string, limit: number): Promise<unknown> {
  const entries: Summary[] = [];
  let cursor: string | null = id;
  while (cursor !== null && entries.length < limit) {
    const changeset: ChangesetJson = await repo.changeset(cursor);
    entries.push(summarize(changeset));
    cursor = changeset.parents[0] ?? null;
  }
  return { entries, next: cursor };
}

async function entry(repo: Repo, id: string, path: string): Promise<unknown> {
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
  while (level.length > 0) {
    const trees = await parallel(level, FETCH_PARALLEL_MAX, (dir) => repo.tree(dir.hash));
    const next: { prefix: string; hash: string }[] = [];
    level.forEach((dir, index) => {
      for (const item of trees[index]) {
        const path = dir.prefix + item.name;
        if (item.kind === "dir") {
          out.push(path + "/");
          next.push({ prefix: path + "/", hash: item.hash });
        } else {
          out.push(path);
        }
      }
    });
    if (out.length >= max) {
      partial.push(...next.map((dir) => dir.prefix));
      break;
    }
    level = next;
  }
  return { paths: out, partial };
}

async function diff(repo: Repo, id: string): Promise<unknown> {
  const changeset = await repo.changeset(id);
  const parent = changeset.parents[0] ?? null;
  const parentRoot = parent === null ? null : await repo.rootTree(parent);
  const shown = changeset.changes.slice(0, DIFF_FILES_MAX);
  const files = await parallel(shown, FETCH_PARALLEL_MAX, async (change) => {
    const old = parentRoot === null ? null : await repo.lookup(parentRoot, change.path);
    const oldFile = old !== null && old.kind !== "dir" ? old : null;
    const status = change.op === "delete" ? "deleted" : oldFile === null ? "added" : oldFile.hash === change.blob ? "mode" : "modified";
    return {
      path: change.path,
      status,
      kind: change.kind ?? oldFile?.kind ?? "file",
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

async function blame(repo: Repo, id: string, path: string): Promise<unknown> {
  if (path === "") throw new ApiError(400, "blame wants a path");
  const ranges = decodeBlame(await repo.proto("/v1/blame/" + id + "/" + pathTarget(path)));
  const ids = [...new Set(ranges.map((range) => range.id))].slice(0, BLAME_CHANGESETS_MAX);
  return { ranges, changesets: await summaries(repo, ids) };
}

async function history(repo: Repo, id: string, path: string, limit: number): Promise<unknown> {
  if (path === "") return log(repo, id, limit);
  const ids = decodeHashes(await repo.proto("/v1/history/" + id + "/" + pathTarget(path) + "?limit=" + limit));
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

async function repos(env: UiEnv): Promise<Response> {
  const listed = new Map<string, Record<string, unknown>>();
  if (env.HUB) {
    const response = await env.HUB.get(env.HUB.idFromName(HUB_NAME)).fetch("https://hub/hub/list");
    for (const repo of (await response.json()) as Record<string, unknown>[]) listed.set(String(repo.name), repo);
  }
  try {
    const objects = await env.OBJECTS.list({ delimiter: "/", limit: R2_LIST_REPOS_MAX });
    for (const prefix of objects.delimitedPrefixes) {
      const name = prefix.replace(/\/$/, "");
      if (REPO_NAME.test(name) && !listed.has(name)) listed.set(name, { name, heads: {}, lands: 0, updated: 0 });
    }
  } catch {}
  const out = [...listed.values()].sort((left, right) => Number(right.updated) - Number(left.updated) || String(left.name).localeCompare(String(right.name)));
  return json({ repos: out }, FRESH);
}
