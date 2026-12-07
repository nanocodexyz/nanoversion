import { type Answer, BINARY_TYPE, toHex } from "./codec";
import { toResponse } from "./serve";

export const IMMUTABLE_CACHE_CONTROL = "public, max-age=31536000, immutable";
export const RESPONSE_CACHE_BYTES_MAX = 32 * 1024 * 1024;
const ZERO_COST = "do=0,r2-reads=0,r2-writes=0";
const PACK_CHANGESET_PREFIX = "/v1/pack/changeset/";
const PACK_TAG_TREE = 3;
const HASH_BYTES = 32;

interface CachedEntry {
  body: Uint8Array;
  contentType: string;
  etag?: string;
  edgeHeaders?: Record<string, string>;
}

class ResponseCache {
  private entries = new Map<string, CachedEntry>();
  private bytes = 0;

  constructor(readonly bytesMax: number) {
    if (!(bytesMax > 0)) throw new Error("response cache bytes max must be positive");
  }

  get(key: string): CachedEntry | undefined {
    const found = this.entries.get(key);
    if (found === undefined) return undefined;
    this.entries.delete(key);
    this.entries.set(key, found);
    return found;
  }

  set(key: string, entry: CachedEntry): void {
    const size = entry.body.length;
    if (size > this.bytesMax || this.entries.has(key)) return;
    this.entries.set(key, entry);
    this.bytes += size;
    for (const [oldest, evicted] of this.entries) {
      if (this.bytes <= this.bytesMax) break;
      this.entries.delete(oldest);
      this.bytes -= evicted.body.length;
    }
  }

  get size(): number {
    return this.entries.size;
  }

  get bytesHeld(): number {
    return this.bytes;
  }
}

type FlightResult =
  | { kind: "cached"; entry: CachedEntry; cache: string; cost: string }
  | { kind: "streamed"; body: ReadableStream<Uint8Array>; contentType: string; etag?: string; cache: string; cost: string }
  | { kind: "answer"; answer: Answer; headers: Record<string, string> };

export interface CheckoutDeps {
  step(repo: string, target: string): Promise<Answer>;
  storedFrame(repo: string, id: string): Promise<BodyInit | null>;
  costHeaders(): Record<string, string>;
  cacheTier(): string;
  setCacheTier(tier: string): void;
  recordEdgeHit(): void;
}

const responseCache = new ResponseCache(RESPONSE_CACHE_BYTES_MAX);
const inflight = new Map<string, Promise<FlightResult>>();
const counters = { responseHits: 0, cacheApiHits: 0, coalesced: 0, aliasHits: 0 };

function cachedHeaders(entry: CachedEntry, cache: string, cost: string): Record<string, string> {
  const headers: Record<string, string> = {
    "content-type": entry.contentType,
    "cache-control": IMMUTABLE_CACHE_CONTROL,
    "x-nv-cache": cache,
    "x-nv-cost": cost,
  };
  if (entry.etag !== undefined) headers.etag = entry.etag;
  return headers;
}

function edgeHeadersOf(entry: CachedEntry): Record<string, string> {
  if (entry.edgeHeaders === undefined) entry.edgeHeaders = cachedHeaders(entry, "edge", ZERO_COST);
  return entry.edgeHeaders;
}

function edgeStoreResponse(entry: CachedEntry): Response {
  const headers: Record<string, string> = {
    "content-type": entry.contentType,
    "cache-control": IMMUTABLE_CACHE_CONTROL,
  };
  if (entry.etag !== undefined) headers.etag = entry.etag;
  return new Response(entry.body, { status: 200, headers });
}

function packRootHash(body: Uint8Array): Uint8Array | null {
  if (body.length < 37) return null;
  const count = (body[0] | (body[1] << 8) | (body[2] << 16) | (body[3] << 24)) >>> 0;
  if (count < 1 || body[4] !== PACK_TAG_TREE) return null;
  return body.slice(5, 5 + HASH_BYTES);
}

function warmPackAliases(requestUrl: string, context: ExecutionContext, repo: string, target: string, entry: CachedEntry): void {
  if (!target.startsWith(PACK_CHANGESET_PREFIX)) return;
  const changesetHex = target.slice(PACK_CHANGESET_PREFIX.length);
  if (changesetHex.length !== 64) return;
  const rootBytes = packRootHash(entry.body);
  if (rootBytes === null) return;
  const rootHex = toHex(rootBytes);
  const edge = caches.default;
  const treePackKey = "/" + repo + "/v1/pack/tree/" + rootHex;
  if (responseCache.get(treePackKey) === undefined) {
    responseCache.set(treePackKey, entry);
    const treePackRequest = new Request(new URL(treePackKey, requestUrl).toString());
    context.waitUntil(edge.put(treePackRequest, edgeStoreResponse(entry)));
  }
  const rootTreeKey = "/" + repo + "/v1/root-tree/" + changesetHex;
  if (responseCache.get(rootTreeKey) === undefined) {
    const rootEntry: CachedEntry = { body: rootBytes, contentType: BINARY_TYPE };
    responseCache.set(rootTreeKey, rootEntry);
    const rootTreeRequest = new Request(new URL(rootTreeKey, requestUrl).toString());
    context.waitUntil(edge.put(rootTreeRequest, edgeStoreResponse(rootEntry)));
  }
}

function aliasPackHit(repo: string, target: string): CachedEntry | undefined {
  if (!target.startsWith(PACK_CHANGESET_PREFIX)) return undefined;
  const changesetHex = target.slice(PACK_CHANGESET_PREFIX.length);
  if (changesetHex.length !== 64) return undefined;
  const rootEntry = responseCache.get("/" + repo + "/v1/root-tree/" + changesetHex);
  if (rootEntry === undefined || rootEntry.body.length !== HASH_BYTES) return undefined;
  const treePack = responseCache.get("/" + repo + "/v1/pack/tree/" + toHex(rootEntry.body));
  if (treePack === undefined) return undefined;
  responseCache.set("/" + repo + target, treePack);
  counters.aliasHits++;
  return treePack;
}

function contentTypeOf(headers: [string, string][]): string {
  for (const [name, value] of headers) {
    if (name.toLowerCase() === "content-type") return value;
  }
  return BINARY_TYPE;
}

async function resolveCached(
  requestUrl: string,
  context: ExecutionContext,
  repo: string,
  target: string,
  cacheKey: string,
  etag: string | undefined,
  load: () => Promise<FlightResult>,
  deps: CheckoutDeps,
): Promise<Response> {
  const local = responseCache.get(cacheKey) ?? aliasPackHit(repo, target);
  if (local !== undefined) {
    counters.responseHits++;
    deps.recordEdgeHit();
    return new Response(local.body, { status: 200, headers: edgeHeadersOf(local) });
  }
  const existing = inflight.get(cacheKey);
  if (existing !== undefined) {
    const joined = await existing;
    if (joined.kind === "cached") {
      counters.coalesced++;
      deps.recordEdgeHit();
      return new Response(joined.entry.body, { status: 200, headers: edgeHeadersOf(joined.entry) });
    }
    if (joined.kind === "answer") {
      return toResponse(joined.answer, { "x-nv-cost": ZERO_COST });
    }
  }
  const edge = caches.default;
  const edgeRequest = new Request(new URL(cacheKey, requestUrl).toString());
  const runFlight = async (): Promise<FlightResult> => {
    try {
      const hit = await edge.match(edgeRequest);
      if (hit !== undefined) {
        const contentType = hit.headers.get("content-type") ?? BINARY_TYPE;
        const hitEtag = hit.headers.get("etag") ?? etag;
        const contentLength = Number(hit.headers.get("content-length") ?? "0");
        if (hit.body !== null && contentLength > RESPONSE_CACHE_BYTES_MAX) {
          counters.cacheApiHits++;
          return { kind: "streamed", body: hit.body, contentType, etag: hitEtag, cache: "edge", cost: ZERO_COST };
        }
        const body = new Uint8Array(await hit.arrayBuffer());
        const entry: CachedEntry = { body, contentType, etag: hitEtag };
        responseCache.set(cacheKey, entry);
        warmPackAliases(requestUrl, context, repo, target, entry);
        counters.cacheApiHits++;
        return { kind: "cached", entry, cache: "edge", cost: ZERO_COST };
      }
      const loaded = await load();
      if (loaded.kind === "cached") {
        responseCache.set(cacheKey, loaded.entry);
        context.waitUntil(edge.put(edgeRequest, edgeStoreResponse(loaded.entry)));
        warmPackAliases(requestUrl, context, repo, target, loaded.entry);
      }
      return loaded;
    } finally {
      if (inflight.get(cacheKey) === flight) inflight.delete(cacheKey);
    }
  };
  const flight = runFlight();
  inflight.set(cacheKey, flight);
  const result = await flight;
  if (result.kind === "cached") {
    if (result.cache === "edge") deps.recordEdgeHit();
    return new Response(result.entry.body, { status: 200, headers: cachedHeaders(result.entry, result.cache, result.cost) });
  }
  if (result.kind === "streamed") {
    if (result.cache === "edge") deps.recordEdgeHit();
    const headers: Record<string, string> = {
      "content-type": result.contentType,
      "cache-control": IMMUTABLE_CACHE_CONTROL,
      "x-nv-cache": result.cache,
      "x-nv-cost": result.cost,
    };
    if (result.etag !== undefined) headers.etag = result.etag;
    const response = new Response(result.body, { status: 200, headers });
    if (result.cache !== "edge") context.waitUntil(edge.put(edgeRequest, response.clone()));
    return response;
  }
  return toResponse(result.answer, result.headers);
}

export function checkoutObject(
  request: Request,
  context: ExecutionContext,
  repo: string,
  endpoint: string,
  id: string,
  deps: CheckoutDeps,
): Promise<Response> {
  const target = "/v1/" + endpoint + "/" + id;
  const cacheKey = "/" + repo + target;
  const etag = '"' + id.slice(id.indexOf("/") + 1) + '"';
  return resolveCached(
    request.url,
    context,
    repo,
    target,
    cacheKey,
    etag,
    async () => {
      const body = endpoint === "frame" ? await deps.storedFrame(repo, id) : null;
      if (body instanceof Uint8Array) {
        const headers = deps.costHeaders();
        return { kind: "cached", entry: { body, contentType: BINARY_TYPE, etag }, cache: deps.cacheTier() || "store", cost: headers["x-nv-cost"] };
      }
      if (body instanceof ReadableStream) {
        const headers = deps.costHeaders();
        return { kind: "streamed", body, contentType: BINARY_TYPE, etag, cache: deps.cacheTier() || "store", cost: headers["x-nv-cost"] };
      }
      const answer = await deps.step(repo, target);
      const headers = deps.costHeaders();
      if (answer.status !== 200) return { kind: "answer", answer, headers };
      return {
        kind: "cached",
        entry: { body: answer.body, contentType: contentTypeOf(answer.headers), etag },
        cache: deps.cacheTier() || "store",
        cost: headers["x-nv-cost"],
      };
    },
    deps,
  );
}

export function checkoutImmutable(
  request: Request,
  context: ExecutionContext,
  repo: string,
  target: string,
  deps: CheckoutDeps,
): Promise<Response> {
  const cacheKey = "/" + repo + target;
  return resolveCached(
    request.url,
    context,
    repo,
    target,
    cacheKey,
    undefined,
    async () => {
      deps.setCacheTier("store");
      const answer = await deps.step(repo, target);
      const headers = deps.costHeaders();
      if (answer.status !== 200) return { kind: "answer", answer, headers };
      return {
        kind: "cached",
        entry: { body: answer.body, contentType: contentTypeOf(answer.headers) },
        cache: "store",
        cost: headers["x-nv-cost"],
      };
    },
    deps,
  );
}

export function checkoutStats(): string[] {
  return [
    "edge_response_hits " + counters.responseHits,
    "edge_cache_api_hits " + counters.cacheApiHits,
    "edge_coalesced " + counters.coalesced,
    "edge_alias_hits " + counters.aliasHits,
    "edge_response_cache_objects " + responseCache.size,
    "edge_response_cache_bytes " + responseCache.bytesHeld,
  ];
}
