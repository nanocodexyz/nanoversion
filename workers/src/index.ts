import { BINARY_TYPE, isObjectPath, rawFrame } from "./codec";
import { ObjectCache, counters } from "./objects";
import { type Env, dropEngine, engines, route, toResponse } from "./serve";
import { type Call, flush, newContext, objectKey, run, unavailable } from "./steps";

import { authorize } from "./auth";

export { RepoObject } from "./repo";

const IMMUTABLE = "public, max-age=31536000, immutable";
const REPO_ENDPOINTS: Record<string, Set<string>> = {
  GET: new Set(["ref", "refs", "stats"]),
  POST: new Set(["land", "ref", "write"]),
};

let cache: ObjectCache | null = null;
const totals = { ...counters(), requests: 0, edgeHits: 0, isolateHits: 0, storeReads: 0 };

function isolateCache(env: Env): ObjectCache {
  cache ??= new ObjectCache(Number(env.CACHE_BYTES_MAX));
  return cache;
}

export default {
  async fetch(request: Request, env: Env, context: ExecutionContext): Promise<Response> {
    const url = new URL(request.url);
    const routed = route(url.pathname);
    if (routed === null) return new Response("no route: use /v1/... or /<repo>/v1/...", { status: 404 });
    totals.requests++;
    const endpoint = routed.path.split("/")[2] ?? "";
    if (endpoint === "edge") return new Response("internal endpoint", { status: 404 });
    const refused = await authorize(engines(), env.NV_AUTH_KEYS, routed.repo, request, routed.path + url.search, endpoint);
    if (refused !== null) return refused;
    if (REPO_ENDPOINTS[request.method]?.has(endpoint)) {
      const stub = env.REPOS.get(env.REPOS.idFromName(routed.repo));
      const forwarded = await stub.fetch(new Request(request.url.replace(url.pathname, "/" + routed.repo + routed.path), request));
      if (endpoint !== "stats") return forwarded;
      return new Response((await forwarded.text()) + edgeStats(env), { headers: { "content-type": "text/plain" } });
    }
    const call: Call = { method: request.method, target: routed.path + url.search, body: new Uint8Array(await request.arrayBuffer()) };
    if (request.method === "GET" && (endpoint === "object" || endpoint === "frame")) {
      const [, , , namespace, hex] = routed.path.split("/");
      if (isObjectPath(namespace, hex)) return objectGet(request, env, context, routed.repo, endpoint, namespace + "/" + hex, call);
    }
    return stateless(env, routed.repo, call);
  },
};

async function stateless(env: Env, repo: string, call: Call): Promise<Response> {
  const context = newContext(repo, isolateCache(env), null);
  try {
    const answer = await run(engines, env.OBJECTS, context, call);
    await flush(env.OBJECTS, context);
    return toResponse(answer, { "x-nv-rounds": String(context.counters.rounds) });
  } catch (error) {
    dropEngine();
    return toResponse(unavailable(engines, "edge: " + String(error)));
  } finally {
    for (const key of ["steps", "rounds", "fetched", "fetchedBytes", "put", "putBytes"] as const) totals[key] += context.counters[key];
  }
}

async function objectGet(request: Request, env: Env, context: ExecutionContext, repo: string, endpoint: string, id: string, call: Call): Promise<Response> {
  const edge = caches.default;
  const key = new Request(new URL("/" + repo + "/v1/" + endpoint + "/" + id, request.url).toString());
  const hit = await edge.match(key);
  if (hit !== undefined) {
    totals.edgeHits++;
    return hit;
  }
  let bytes = isolateCache(env).get(id);
  if (bytes !== undefined) {
    totals.isolateHits++;
  } else {
    const object = await env.OBJECTS.get(objectKey(repo, id));
    totals.storeReads++;
    if (object === null) return stateless(env, repo, call);
    bytes = new Uint8Array(await object.arrayBuffer());
    isolateCache(env).set(id, bytes);
  }
  const body = endpoint === "frame" ? rawFrame(bytes) : bytes;
  const response = new Response(body, { headers: { "content-type": BINARY_TYPE, "cache-control": IMMUTABLE, etag: '"' + id.split("/")[1] + '"' } });
  context.waitUntil(edge.put(key, response.clone()));
  return response;
}

function edgeStats(env: Env): string {
  const held = isolateCache(env);
  const lines = Object.entries(totals).map(([key, value]) => "edge_" + key + " " + value);
  lines.push("edge_cache_objects " + held.size, "edge_cache_bytes " + held.bytesHeld);
  return lines.join("\n") + "\n";
}
