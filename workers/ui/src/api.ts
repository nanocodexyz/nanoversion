export interface Summary {
  id: string;
  parents: string[];
  author: string;
  message: string;
  time: number;
  files: number;
  paths: { path: string; op: string }[];
}

export interface LandEvent extends Summary {
  repo: string;
  ref: string;
  previous: string | null;
  rebased: boolean;
  attempts: number;
}

export interface LiveItem {
  repo: string;
  heads: Record<string, string>;
  lands: LandEvent[];
  more: number;
}

export interface RepoRecord {
  name: string;
  heads: Record<string, string>;
  lands: number;
  updated: number;
  last: LandEvent | null;
}

export interface Entry {
  name: string;
  kind: "dir" | "file" | "exec" | "link";
  hash: string;
  bytes: number;
}

export interface Change {
  path: string;
  op: "put" | "delete";
  kind?: string;
  blob?: string;
  bytes?: number;
}

export interface Changeset {
  id: string;
  parents: string[];
  author: string;
  message: string;
  time: number;
  changes: Change[];
  root: string;
}

export interface DiffFile {
  path: string;
  status: "added" | "modified" | "deleted" | "mode";
  kind: string;
  oldBlob: string | null;
  oldBytes: number;
  newBlob: string | null;
  newBytes: number;
}

export type Located = { path: string; kind: "dir"; hash: string; root: string; entries: Entry[] } | { path: string; kind: "file" | "exec" | "link"; hash: string; bytes: number; root: string };

const held = new Map<string, Promise<unknown>>();
const HELD_MAX = 500;

async function load<T>(url: string): Promise<T> {
  const response = await fetch(url);
  const body = (await response.json()) as T & { error?: string };
  if (!response.ok) throw new Error(body.error ?? response.status + " " + response.statusText);
  return body;
}

function forever<T>(url: string): Promise<T> {
  let promise = held.get(url) as Promise<T> | undefined;
  if (!promise) {
    if (held.size >= HELD_MAX) held.delete(held.keys().next().value as string);
    promise = load<T>(url);
    promise.catch(() => held.delete(url));
    held.set(url, promise);
  }
  return promise;
}

const enc = (path: string) => path.split("/").map(encodeURIComponent).join("/");
const base = (repo: string) => "/api/r/" + repo;

export const api = {
  repos: () => load<{ repos: RepoRecord[] }>("/api/repos"),
  refs: (repo: string) => load<{ refs: { name: string; id: string }[] }>(base(repo) + "/refs"),
  ref: (repo: string, name: string) => load<{ name: string; id: string | null }>(base(repo) + "/ref/" + enc(name)),
  changeset: (repo: string, id: string) => forever<Changeset>(base(repo) + "/changeset/" + id),
  log: (repo: string, id: string, limit = 30) => forever<{ entries: Summary[]; next: string | null }>(base(repo) + "/log/" + id + "?limit=" + limit),
  entry: (repo: string, id: string, path: string) => forever<Located>(base(repo) + "/entry/" + id + (path ? "/" + enc(path) : "")),
  paths: (repo: string, tree: string) => forever<{ paths: string[]; partial: string[] }>(base(repo) + "/paths/" + tree),
  diff: (repo: string, id: string) => forever<{ changeset: Summary; files: DiffFile[]; truncated: number }>(base(repo) + "/diff/" + id),
  blame: (repo: string, id: string, path: string) => forever<{ ranges: { start: number; end: number; id: string }[]; changesets: Record<string, Summary> }>(base(repo) + "/blame/" + id + "/" + enc(path)),
  history: (repo: string, id: string, path: string) => forever<{ entries: Summary[] }>(base(repo) + "/history/" + id + "/" + enc(path) + "?limit=100"),
  blobUrl: (repo: string, hash: string) => "/" + repo + "/v1/object/blob/" + hash,
  async blob(repo: string, hash: string): Promise<Uint8Array> {
    const response = await fetch(api.blobUrl(repo, hash));
    if (!response.ok) throw new Error("blob " + hash.slice(0, 10) + ": " + response.status);
    return new Uint8Array(await response.arrayBuffer());
  },
};

const utf8 = new TextDecoder("utf-8", { fatal: false });

export function isBinary(bytes: Uint8Array): boolean {
  const window = Math.min(bytes.length, 8000);
  for (let index = 0; index < window; index++) if (bytes[index] === 0) return true;
  return false;
}

export function text(bytes: Uint8Array): string {
  return utf8.decode(bytes);
}
