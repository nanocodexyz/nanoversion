import {
  BINARY_TYPE,
  type BlameRange,
  type Change,
  type Changeset,
  type ChangesetInput,
  type FileKind,
  type HashHex,
  ID_HEADER,
  ID_SCHEME,
  type LandOutcome,
  type MergeRequest,
  type Namespace,
  OBJECTS_WANTS_MAX,
  REFUSAL_HEADER,
  type RefEntry,
  type Refusal,
  type TreeEntry,
  type WriteRequest,
  type WriteResponse,
  compareUtf8Paths,
  decodeBlame,
  decodeBool,
  decodeChanges,
  decodeChangeset,
  decodeFile,
  decodeHash,
  decodeHashes,
  decodeLand,
  decodeObjects,
  decodeOptionHash,
  decodeRefs,
  decodeRefusal,
  decodeTree,
  decodeWriteResponse,
  encodeCas,
  encodeChangeset,
  encodeMergeRequest,
  encodeWants,
  encodeWriteRequest,
  isHashHex,
  percentEncode,
} from "./codec.ts";

export type NanoversionErrorCode = Refusal["kind"] | "http" | "protocol";

export class NanoversionError extends Error {
  readonly code: NanoversionErrorCode;
  readonly status: number;
  readonly refusal?: Refusal;

  constructor(message: string, opts: { code: NanoversionErrorCode; status: number; refusal?: Refusal }) {
    super(message);
    this.name = "NanoversionError";
    this.code = opts.code;
    this.status = opts.status;
    this.refusal = opts.refusal;
  }
}

export class ConflictError extends NanoversionError {
  readonly paths: string[];

  constructor(paths: string[], status = 409) {
    super(`nanoversion conflict on ${paths.length} path(s): ${paths.join(", ")}`, {
      code: "conflict",
      status,
      refusal: { kind: "conflict", paths },
    });
    this.name = "ConflictError";
    this.paths = paths;
  }
}

export class AlreadyPresentError extends NanoversionError {
  readonly onto: HashHex;

  constructor(onto: HashHex, status = 409) {
    super(`nanoversion changeset already present on ${onto}`, {
      code: "already_present",
      status,
      refusal: { kind: "already_present", onto },
    });
    this.name = "AlreadyPresentError";
    this.onto = onto;
  }
}

export interface WalkFileEntry {
  path: string;
  kind: FileKind;
  blob: HashHex;
  bytes: number;
}

export interface NanoversionClientOptions {
  url: string;
  token?: string;
  fetch?: typeof globalThis.fetch;
  timeoutMs?: number;
}

function formatRefusalMessage(refusal: Refusal): string {
  switch (refusal.kind) {
    case "store":
      return `nanoversion store ${refusal.error.kind}: ${"what" in refusal.error ? refusal.error.what : `${refusal.error.namespace}/${refusal.error.key}`}`;
    case "missing":
      return `nanoversion missing ${refusal.what}: ${refusal.key}`;
    case "corrupt":
      return `nanoversion corrupt ${refusal.what}: ${refusal.key}`;
    case "invalid":
      return `nanoversion invalid: ${refusal.what}`;
    case "full":
      return `nanoversion limit exceeded (${refusal.bound}=${refusal.value})`;
    case "conflict":
      return `nanoversion conflict on ${refusal.paths.join(", ")}`;
    case "contended":
      return `nanoversion contended after ${refusal.attempts} attempt(s)`;
    case "already_present":
      return `nanoversion already present on ${refusal.onto}`;
    case "unauthenticated":
      return `nanoversion unauthenticated: ${refusal.reason}`;
    case "forbidden":
      return `nanoversion forbidden: ${refusal.reason}`;
  }
}

const textDecoder = new TextDecoder("utf-8", { fatal: false });

export class NanoversionClient {
  readonly baseUrl: string;
  private readonly token?: string;
  private readonly fetchImpl: typeof globalThis.fetch;
  private readonly timeoutMs?: number;

  constructor(options: NanoversionClientOptions | string) {
    const opts = typeof options === "string" ? { url: options } : options;
    if (!opts.url) {
      throw new Error("NanoversionClient requires a non-empty url");
    }
    this.baseUrl = opts.url.replace(/\/+$/, "");
    this.token = opts.token;
    this.fetchImpl = opts.fetch ?? globalThis.fetch.bind(globalThis);
    this.timeoutMs = opts.timeoutMs;
  }

  private async call(method: "GET" | "POST", target: string, body?: Uint8Array): Promise<Uint8Array> {
    const headers: Record<string, string> = {
      [ID_HEADER]: ID_SCHEME,
    };
    if (this.token) {
      headers.authorization = `Bearer ${this.token}`;
    }
    if (method === "POST") {
      headers["content-type"] = BINARY_TYPE;
    }

    const controller = this.timeoutMs !== undefined ? new AbortController() : undefined;
    const timer =
      controller !== undefined && this.timeoutMs !== undefined
        ? setTimeout(() => controller.abort(), this.timeoutMs)
        : undefined;

    let response: Response;
    try {
      const requestBody = body === undefined ? undefined : new Uint8Array(body);
      response = await this.fetchImpl(`${this.baseUrl}${target}`, {
        method,
        headers,
        body: method === "POST" ? requestBody : undefined,
        signal: controller?.signal,
      });
    } catch (error) {
      throw new NanoversionError(`HTTP ${method} ${target} failed: ${error instanceof Error ? error.message : String(error)}`, {
        code: "http",
        status: 0,
      });
    } finally {
      if (timer !== undefined) clearTimeout(timer);
    }

    const serverScheme = response.headers.get(ID_HEADER);
    if (serverScheme !== null && serverScheme !== ID_SCHEME) {
      throw new NanoversionError(`server uses object id scheme ${serverScheme}, expected ${ID_SCHEME}`, {
        code: "invalid",
        status: response.status,
      });
    }

    const responseBytes = new Uint8Array(await response.arrayBuffer());
    if (response.status === 200) {
      return responseBytes;
    }

    if (response.headers.get(REFUSAL_HEADER) !== null) {
      let refusal: Refusal;
      try {
        refusal = decodeRefusal(responseBytes);
      } catch (err) {
        throw new NanoversionError(
          `failed to decode refusal (HTTP ${response.status}): ${err instanceof Error ? err.message : String(err)}`,
          { code: "protocol", status: response.status },
        );
      }
      if (refusal.kind === "conflict") {
        throw new ConflictError(refusal.paths, response.status);
      }
      if (refusal.kind === "already_present") {
        throw new AlreadyPresentError(refusal.onto, response.status);
      }
      throw new NanoversionError(formatRefusalMessage(refusal), {
        code: refusal.kind,
        status: response.status,
        refusal,
      });
    }

    const detail = textDecoder.decode(responseBytes).trim();
    throw new NanoversionError(
      `HTTP ${response.status} for ${method} ${target}${detail ? `: ${detail}` : ""}`,
      { code: "http", status: response.status },
    );
  }

  private async resolveRev(rev: string): Promise<HashHex> {
    if (isHashHex(rev)) return rev;
    const id = await this.getRef(rev);
    if (id === null) {
      throw new NanoversionError(`ref not found: ${rev}`, {
        code: "missing",
        status: 404,
      });
    }
    return id;
  }

  async health(): Promise<boolean> {
    const bytes = await this.call("GET", "/v1/health");
    return textDecoder.decode(bytes) === "ok";
  }

  async getRef(name: string): Promise<HashHex | null> {
    const bytes = await this.call("GET", `/v1/ref/${percentEncode(name, true)}`);
    return decodeOptionHash(bytes);
  }

  async listRefs(prefix = ""): Promise<RefEntry[]> {
    const query = prefix ? `?prefix=${percentEncode(prefix, false)}` : "";
    const bytes = await this.call("GET", `/v1/refs${query}`);
    return decodeRefs(bytes);
  }

  async compareAndSwap(ref: string, expected: HashHex | null, next: HashHex): Promise<boolean> {
    const bytes = await this.call("POST", `/v1/ref/${percentEncode(ref, true)}`, encodeCas(expected, next));
    return decodeBool(bytes);
  }

  async getChangeset(id: HashHex): Promise<Changeset> {
    const bytes = await this.call("GET", `/v1/changeset/${id}`);
    return decodeChangeset(id, bytes);
  }

  async getRootTree(rev: string): Promise<HashHex> {
    const id = await this.resolveRev(rev);
    const bytes = await this.call("GET", `/v1/root-tree/${id}`);
    return decodeHash(bytes);
  }

  async getTree(hash: HashHex): Promise<TreeEntry[]> {
    const bytes = await this.call("GET", `/v1/object/tree/${hash}`);
    return decodeTree(bytes);
  }

  async getBlob(hash: HashHex): Promise<Uint8Array> {
    return this.call("GET", `/v1/object/blob/${hash}`);
  }

  async putBlob(bytes: Uint8Array): Promise<HashHex> {
    const response = await this.call("POST", "/v1/blob", bytes);
    return decodeHash(response);
  }

  async getObjects(wants: Array<{ namespace: Namespace; hash: HashHex }>): Promise<Array<Uint8Array | null>> {
    if (wants.length === 0) return [];
    const results: Array<Uint8Array | null> = [];
    while (results.length < wants.length) {
      const batch = wants.slice(results.length, results.length + OBJECTS_WANTS_MAX);
      const bytes = await this.call("POST", "/v1/objects", encodeWants(batch));
      const answered = decodeObjects(bytes);
      if (answered.length === 0 || answered.length > batch.length) {
        throw new NanoversionError(`objects batch answered ${answered.length} of ${batch.length}`, {
          code: "protocol",
          status: 200,
        });
      }
      for (const item of answered) {
        results.push(item);
      }
    }
    return results;
  }

  async readFile(rev: string, path: string): Promise<Uint8Array | null> {
    const id = await this.resolveRev(rev);
    const bytes = await this.call("GET", `/v1/file/${id}/${percentEncode(path, true)}`);
    return decodeFile(bytes);
  }

  async diff(from: string, to: string): Promise<Change[]> {
    const [fromId, toId] = await Promise.all([this.resolveRev(from), this.resolveRev(to)]);
    const bytes = await this.call("GET", `/v1/diff/${fromId}/${toId}`);
    return decodeChanges(bytes);
  }

  async mergeBase(a: string, b: string): Promise<HashHex | null> {
    const [aId, bId] = await Promise.all([this.resolveRev(a), this.resolveRev(b)]);
    const bytes = await this.call("GET", `/v1/merge-base/${aId}/${bId}`);
    return decodeOptionHash(bytes);
  }

  async isAncestor(ancestor: string, descendant: string): Promise<boolean> {
    const [ancId, descId] = await Promise.all([this.resolveRev(ancestor), this.resolveRev(descendant)]);
    const bytes = await this.call("GET", `/v1/is-ancestor/${ancId}/${descId}`);
    return decodeBool(bytes);
  }

  async write(req: WriteRequest): Promise<WriteResponse> {
    const bytes = await this.call("POST", "/v1/write", encodeWriteRequest(req));
    return decodeWriteResponse(bytes);
  }

  async commit(changeset: ChangesetInput): Promise<HashHex> {
    const bytes = await this.call("POST", "/v1/commit", encodeChangeset(changeset));
    return decodeHash(bytes);
  }

  async land(ref: string, changeset: HashHex): Promise<LandOutcome> {
    const bytes = await this.call("POST", `/v1/land/${percentEncode(ref, true)}/${changeset}`);
    return decodeLand(bytes);
  }

  async merge(req: MergeRequest): Promise<HashHex> {
    const bytes = await this.call("POST", "/v1/merge", encodeMergeRequest(req));
    return decodeHash(bytes);
  }

  async rebase(changeset: HashHex, onto: HashHex): Promise<HashHex> {
    const bytes = await this.call("POST", `/v1/rebase/${changeset}/${onto}`);
    return decodeHash(bytes);
  }

  async history(rev: string, path: string, limit?: number): Promise<HashHex[]> {
    const id = await this.resolveRev(rev);
    const query = limit !== undefined ? `?limit=${Math.trunc(limit)}` : "";
    const bytes = await this.call("GET", `/v1/history/${id}/${percentEncode(path, true)}${query}`);
    return decodeHashes(bytes);
  }

  async blame(rev: string, path: string): Promise<BlameRange[]> {
    const id = await this.resolveRev(rev);
    const bytes = await this.call("GET", `/v1/blame/${id}/${percentEncode(path, true)}`);
    return decodeBlame(bytes);
  }

  async walkTree(rev: string): Promise<WalkFileEntry[]> {
    const revId = await this.resolveRev(rev);
    const rootTreeHash = await this.getRootTree(revId);
    const files: WalkFileEntry[] = [];
    const treeCache = new Map<HashHex, TreeEntry[]>();
    let frontier: Array<{ prefix: string; hash: HashHex }> = [{ prefix: "", hash: rootTreeHash }];

    while (frontier.length > 0) {
      const missingHashes: HashHex[] = [];
      const seen = new Set<HashHex>();
      for (const node of frontier) {
        if (!treeCache.has(node.hash) && !seen.has(node.hash)) {
          seen.add(node.hash);
          missingHashes.push(node.hash);
        }
      }

      if (missingHashes.length > 0) {
        let remaining = missingHashes;
        for (let attempt = 0; attempt < 4 && remaining.length > 0; attempt++) {
          if (attempt > 0) {
            await new Promise((r) => setTimeout(r, 15 * attempt));
            await this.getRootTree(revId);
          }
          const fetched = await this.getObjects(remaining.map((hash) => ({ namespace: "tree" as const, hash })));
          const stillMissing: HashHex[] = [];
          for (let i = 0; i < remaining.length; i++) {
            const raw = fetched[i];
            const hash = remaining[i]!;
            if (raw === null || raw === undefined) {
              stillMissing.push(hash);
            } else {
              treeCache.set(hash, decodeTree(raw));
            }
          }
          remaining = stillMissing;
        }
        if (remaining.length > 0) {
          throw new NanoversionError(`missing tree object ${remaining[0]!}`, {
            code: "missing",
            status: 404,
          });
        }
      }

      const nextFrontier: Array<{ prefix: string; hash: HashHex }> = [];
      for (const node of frontier) {
        const entries = treeCache.get(node.hash)!;
        for (const entry of entries) {
          const fullPath = node.prefix ? `${node.prefix}/${entry.name}` : entry.name;
          if (entry.kind === "dir") {
            nextFrontier.push({ prefix: fullPath, hash: entry.hash });
          } else {
            files.push({
              path: fullPath,
              kind: entry.kind,
              blob: entry.hash,
              bytes: entry.bytes,
            });
          }
        }
      }
      frontier = nextFrontier;
    }

    files.sort((a, b) => compareUtf8Paths(a.path, b.path));
    return files;
  }
}
