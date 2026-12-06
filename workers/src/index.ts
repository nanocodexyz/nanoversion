import { type Answer, BINARY_TYPE, concat, decodeCommitted, decodeWants, encodeObjects, encodeWants, frameIsSelfContained, fromHex, isObjectPath } from "./codec";
import { TRAIN_BYTES_PATH } from "./combiner";
import { type CacheView, ObjectCache, FETCH_PARALLEL_MAX, counters, parallel } from "./objects";
import { DictionaryRef } from "./refs";
import { type Env, dropEngine, engines, route, toResponse } from "./serve";
import { type Call, type Lookaside, flush, newContext, objectKey, run, unavailable } from "./steps";

import { authorize } from "./auth";
import { laneCount, laneName, laneOf, mergeRefLists, refOfTarget, scopeOf, sumStats } from "./lanes";
import { handleUi } from "./ui/api";
import { writeLandRef } from "./ui/wire";
import { LANE_HEADER, SERVER_TIMING_HEADER, serverTiming } from "./timing";

export { RepoObject } from "./repo";
export { HubObject } from "./ui/hub";

const IMMUTABLE = "public, max-age=31536000, immutable";
const COMMIT_PATH = "/v1/edge/commit";
const COMMITTED_HEADER = "x-nv-committed";
const DICTIONARY_RECHECK_MS = 5_000;
const OBJECTS_WANTS_MAX = 4096;
const OBJECTS_RESPONSE_BYTES_MAX = 32 * 1024 * 1024;
const FRAME_BUFFER_BYTES_MAX = 1024 * 1024;
const SEED_BYTES_MAX = 16 * 1024 * 1024;
const LANE_STAT = /^repo_(land_|rpc_|calls |batches |storeReads |storeReadMs |siblingReads |lookasides |computeMs )/;
const REPO_ENDPOINTS: Record<string, Set<string>> = {
  GET: new Set(["ref", "refs"]),
  POST: new Set(["land", "ref"]),
};

let cache: ObjectCache | null = null;
const laneCounts = new Map<string, number>();
const laneAsks = new Map<string, Promise<number>>();
const dictionaries = new Map<string, { hash: Uint8Array | undefined; checkedMs: number }>();
const totals = { ...counters(), lookasides: 0, requests: 0, edgeHits: 0, isolateHits: 0, objectStoreReads: 0, durableCalls: 0, framesFast: 0, framesStepped: 0, trained: 0, trainMs: 0 };

interface Cost {
  durable: number;
  storeReads: number;
  storeWrites: number;
  cache: string;
  startedMs: number;
  timing?: string;
  lane?: number;
  background(work: Promise<unknown>): void;
}

function cost(context: ExecutionContext): Cost {
  return { durable: 0, storeReads: 0, storeWrites: 0, cache: "", startedMs: performance.now(), background: (work) => context.waitUntil(work) };
}

function isolateCache(env: Env): ObjectCache {
  cache ??= new ObjectCache(Number(env.CACHE_BYTES_MAX));
  return cache;
}

function repoCache(env: Env, repo: string): CacheView {
  return isolateCache(env).scoped(repo + "/");
}

function laneStub(env: Env, repo: string, lane: number): DurableObjectStub<import("./repo").RepoObject> {
  return env.REPOS.get(env.REPOS.idFromName(laneName(repo, lane)));
}

async function lanesOf(env: Env, repo: string, spent: Cost): Promise<number> {
  const known = laneCounts.get(repo);
  if (known !== undefined) return known;
  let asked = laneAsks.get(repo);
  if (asked === undefined) {
    spent.durable++;
    totals.durableCalls++;
    asked = laneStub(env, repo, 0).lanes(repo, laneCount(env.LANES));
    laneAsks.set(repo, asked);
  }
  try {
    const lanes = await asked;
    laneCounts.set(repo, lanes);
    return lanes;
  } finally {
    laneAsks.delete(repo);
  }
}

function lookaside(env: Env, repo: string, spent: Cost, lanes: number, preferred: number | null): Lookaside {
  const ask = async (lane: number, ids: string[]): Promise<[string, Uint8Array][]> => {
    spent.durable++;
    totals.durableCalls++;
    totals.lookasides++;
    return (await laneStub(env, repo, lane).objects(scopeOf(repo, lanes, lane), ids, true)) as [string, Uint8Array][];
  };
  return async (ids) => {
    const first = preferred ?? 0;
    const found = await ask(first, ids);
    if (lanes === 1 || found.length === ids.length) return found;
    const have = new Set(found.map(([id]) => id));
    const rest = ids.filter((id) => !have.has(id));
    const others = Array.from({ length: lanes }, (_, lane) => lane).filter((lane) => lane !== first);
    for (const answer of await Promise.all(others.map((lane) => ask(lane, rest)))) {
      for (const [id, bytes] of answer) {
        if (have.has(id)) continue;
        have.add(id);
        found.push([id, bytes]);
      }
    }
    return found;
  };
}

function costHeaders(spent: Cost): Record<string, string> {
  const headers: Record<string, string> = { "x-nv-cost": "do=" + spent.durable + ",r2-reads=" + spent.storeReads + ",r2-writes=" + spent.storeWrites };
  if (spent.cache !== "") headers["x-nv-cache"] = spent.cache;
  if (spent.timing !== undefined) headers[SERVER_TIMING_HEADER] = spent.timing;
  if (spent.lane !== undefined) headers[LANE_HEADER] = String(spent.lane);
  return headers;
}

function dictionaryOf(env: Env, repo: string, spent: Cost): Uint8Array | undefined {
  const known = dictionaries.get(repo);
  if (known !== undefined && (known.hash !== undefined || Date.now() - known.checkedMs < DICTIONARY_RECHECK_MS)) return known.hash;
  dictionaries.set(repo, { hash: undefined, checkedMs: Date.now() });
  spent.background(refreshDictionary(env, repo, spent).catch((error) => console.error("dictionary check for " + repo + " failed: " + String(error))));
  return undefined;
}

async function refreshDictionary(env: Env, repo: string, spent: Cost): Promise<void> {
  spent.durable++;
  totals.durableCalls++;
  const lanes = await lanesOf(env, repo, spent);
  const answered = await laneStub(env, repo, 0).dictionaryOrTrain(scopeOf(repo, lanes, 0));
  const hash = answered.hash ?? undefined;
  if (answered.train !== null) spent.background(trainFor(env, repo, lanes, answered.train));
  const learned = dictionaries.get(repo)?.hash;
  dictionaries.set(repo, { hash: hash ?? learned, checkedMs: Date.now() });
}

async function trainFor(env: Env, repo: string, lanes: number, ids: string[]): Promise<void> {
  const spent: Cost = { durable: 0, storeReads: 0, storeWrites: 0, cache: "", startedMs: performance.now(), background: () => {} };
  const context = newContext(repo, repoCache(env, repo), new DictionaryRef(undefined));
  context.index = lookaside(env, repo, spent, lanes, null);
  const started = Date.now();
  try {
    const answer = await run(engines, env.OBJECTS, context, { method: "POST", target: TRAIN_BYTES_PATH, body: encodeWants(ids) });
    if (answer.status !== 200 || answer.body.length === 0) return;
    await laneStub(env, repo, 0).adopt(scopeOf(repo, lanes, 0), answer.body);
    totals.trained++;
    totals.trainMs += Date.now() - started;
  } catch (error) {
    console.error("training a dictionary for " + repo + " failed: " + String(error));
    dropEngine();
  }
}

function learnDictionary(repo: string, hash: Uint8Array | null): void {
  if (hash !== null) dictionaries.set(repo, { hash, checkedMs: Date.now() });
}

const worker = {
  async fetch(request: Request, env: Env, context: ExecutionContext): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname.startsWith("/api/")) return handleUi(request, env, context, (inner) => worker.fetch(inner, env, context));
    const routed = route(url.pathname);
    if (routed === null) return new Response("no route: use /v1/... or /<repo>/v1/...", { status: 404 });
    totals.requests++;
    const endpoint = routed.path.split("/")[2] ?? "";
    if (endpoint === "edge") return new Response("internal endpoint", { status: 404 });
    const refused = await authorize(engines(), env.NV_AUTH_KEYS, routed.repo, request, routed.path + url.search, endpoint);
    if (refused !== null) return refused;
    const spent = cost(context);
    const target = routed.path + url.search;
    const lanes = await lanesOf(env, routed.repo, spent);
    if (endpoint === "stats") {
      const repoStats = await Promise.all(Array.from({ length: lanes }, (_, lane) => laneStub(env, routed.repo, lane).stats(scopeOf(routed.repo, lanes, lane))));
      return new Response(sumStats(repoStats) + "repo_lanes " + lanes + "\n" + laneStats(repoStats) + edgeStats(env), { headers: { "content-type": "text/plain" } });
    }
    if (REPO_ENDPOINTS[request.method]?.has(endpoint)) {
      const body = new Uint8Array(await request.arrayBuffer());
      if (endpoint === "refs" && lanes > 1) return refsEverywhere(env, routed.repo, lanes, target, spent);
      const ref = refOfTarget(routed.path);
      const lane = ref === null ? 0 : laneOf(ref, lanes);
      spent.durable++;
      totals.durableCalls++;
      const answer = await laneStub(env, routed.repo, lane).call(scopeOf(routed.repo, lanes, lane), request.method, target, body);
      return toResponse(answer, costHeaders(spent));
    }
    if (request.method === "GET" && (endpoint === "object" || endpoint === "frame")) {
      const [, , , namespace, hex] = routed.path.split("/");
      if (isObjectPath(namespace, hex)) return objectGet(request, env, context, routed.repo, endpoint, namespace + "/" + hex, spent);
    }
    if (request.method === "GET" && (endpoint === "pack" || endpoint === "root-tree")) return immutableGet(request, env, context, routed.repo, target, spent);
    const call: Call = { method: request.method, target, body: new Uint8Array(await request.arrayBuffer()) };
    if (request.method === "POST" && routed.path === "/v1/frames") return framesPost(env, routed.repo, call, spent);
    if (request.method === "POST" && routed.path === "/v1/write") return write(env, routed.repo, call, spent);
    return stateless(env, routed.repo, call, spent);
  },
};

async function refsEverywhere(env: Env, repo: string, lanes: number, target: string, spent: Cost): Promise<Response> {
  spent.durable += lanes;
  totals.durableCalls += lanes;
  const answers = await Promise.all(Array.from({ length: lanes }, (_, lane) => laneStub(env, repo, lane).call(scopeOf(repo, lanes, lane), "GET", target, new Uint8Array(0))));
  const refused = answers.find((answer) => answer.status !== 200);
  if (refused !== undefined) return toResponse(refused, costHeaders(spent));
  return new Response(mergeRefLists(answers.map((answer) => answer.body)), { headers: { "content-type": BINARY_TYPE, ...costHeaders(spent) } });
}

export default worker;

async function step(env: Env, repo: string, call: Call, spent: Cost): Promise<{ answer: Answer; context: ReturnType<typeof newContext> }> {
  const hash = call.method === "POST" ? dictionaryOf(env, repo, spent) : dictionaries.get(repo)?.hash;
  const context = newContext(repo, repoCache(env, repo), new DictionaryRef(hash));
  context.index = lookaside(env, repo, spent, await lanesOf(env, repo, spent), null);
  try {
    const answer = await run(engines, env.OBJECTS, context, call);
    await flush(env.OBJECTS, context);
    return { answer, context };
  } catch (error) {
    console.error("edge step failed in " + repo + ": " + String(error));
    dropEngine();
    return { answer: unavailable(engines, "edge: " + String(error)), context };
  } finally {
    for (const key of ["storeReads", "storeReadMs", "stepMs", "steps", "rounds", "fetched", "fetchedBytes", "put", "putBytes", "putMs"] as const) totals[key] += context.counters[key];
    spent.storeReads += context.counters.storeReads;
    spent.storeWrites += context.counters.put;
  }
}

async function stateless(env: Env, repo: string, call: Call, spent: Cost): Promise<Response> {
  const { answer, context } = await step(env, repo, call, spent);
  return toResponse(answer, { ...costHeaders(spent), "x-nv-rounds": String(context.counters.rounds) });
}

async function write(env: Env, repo: string, call: Call, spent: Cost): Promise<Response> {
  const begun = performance.now();
  const hash = dictionaryOf(env, repo, spent);
  const lanes = await lanesOf(env, repo, spent);
  const prepared = performance.now();
  const context = newContext(repo, repoCache(env, repo), new DictionaryRef(hash));
  let landsOn: string | null = null;
  try {
    landsOn = writeLandRef(call.body);
  } catch {}
  context.index = lookaside(env, repo, spent, lanes, landsOn === null ? null : laneOf(landsOn, lanes));
  let committed: Answer;
  try {
    committed = await run(engines, env.OBJECTS, context, { method: "POST", target: COMMIT_PATH, body: call.body });
  } catch (error) {
    console.error("edge step failed in " + repo + ": " + String(error));
    dropEngine();
    return toResponse(unavailable(engines, "edge: " + String(error)), costHeaders(spent));
  }
  const commitDone = performance.now();
  const landing = committed.status === 200 && committed.headers.some(([name]) => name === COMMITTED_HEADER);
  const changeset = landing ? decodeCommitted(committed.body) : null;
  const pendingBytes = [...context.pending.values()].reduce((total, object) => total + object.bytes.length, 0);
  const handOff = changeset !== null && pendingBytes <= SEED_BYTES_MAX;
  const written = handOff ? [...context.pending.values()] : await flush(env.OBJECTS, context);
  const seed = changeset === null ? undefined : written.find((object) => object.id === "changeset/" + changeset.hex);
  spent.storeReads += context.counters.storeReads;
  spent.storeWrites += context.counters.put;
  for (const key of ["storeReads", "storeReadMs", "stepMs", "steps", "rounds", "fetched", "fetchedBytes", "put", "putBytes", "putMs"] as const) totals[key] += context.counters[key];
  if (changeset === null) return toResponse(committed, costHeaders(spent));
  const samples: [string, number][] = hash === undefined ? written.filter((object) => object.id.startsWith("blob/")).map((object) => [object.id, object.bytes.length]) : [];
  const seeds = handOff ? written : seed === undefined ? [] : [seed];
  spent.durable++;
  totals.durableCalls++;
  const lane = laneOf(changeset.ref, lanes);
  const handed = performance.now();
  const landed = await laneStub(env, repo, lane).land(scopeOf(repo, lanes, lane), "/v1/land/" + encodeURIComponent(changeset.ref) + "/" + changeset.hex, seeds, samples);
  const answered = performance.now();
  const timing = landed.timing;
  const phases: Record<string, number> = {
    isolate: answered - spent.startedMs,
    admit: begun - spent.startedMs,
    prepare: prepared - begun,
    commit: commitDone - prepared,
    fetch: context.counters.storeReadMs,
    flush: handed - commitDone,
    land: answered - handed,
  };
  if (timing !== null) Object.assign(phases, { queue: timing.queueMs, compute: timing.computeMs, durable: timing.durableMs, rpc: Math.max(0, answered - handed - timing.durableMs), batch: timing.batch });
  spent.timing = serverTiming(phases);
  spent.lane = lane;
  learnDictionary(repo, landed.dictionary);
  for (const object of landed.objects) repoCache(env, repo).set(object.id, object.bytes);
  if (landed.answer.status !== 200) return toResponse(landed.answer, costHeaders(spent));
  const body = concat([fromHex(changeset.hex), Uint8Array.of(1), landed.answer.body]);
  return new Response(body, { headers: { "content-type": BINARY_TYPE, ...costHeaders(spent) } });
}

async function framesOf(env: Env, repo: string, ids: string[], spent: Cost): Promise<Map<string, Uint8Array>> {
  const held = repoCache(env, repo);
  const found = new Map<string, Uint8Array>();
  const missing: string[] = [];
  for (const id of new Set(ids)) {
    const bytes = held.get(id);
    if (bytes !== undefined) found.set(id, bytes);
    else missing.push(id);
  }
  if (missing.length === 0) return found;
  for (const [id, bytes] of await lookaside(env, repo, spent, await lanesOf(env, repo, spent), null)(missing)) {
    found.set(id, bytes);
    held.set(id, bytes);
  }
  await parallel(
    missing.filter((id) => !found.has(id)),
    FETCH_PARALLEL_MAX,
    async (id) => {
      const object = await env.OBJECTS.get(objectKey(repo, id));
      spent.storeReads++;
      totals.objectStoreReads++;
      if (object === null) return;
      const bytes = new Uint8Array(await object.arrayBuffer());
      found.set(id, bytes);
      held.set(id, bytes);
    },
  );
  return found;
}

async function framesPost(env: Env, repo: string, call: Call, spent: Cost): Promise<Response> {
  const ids = decodeWants(call.body, OBJECTS_WANTS_MAX);
  if (ids === null) return stateless(env, repo, call, spent);
  const frames = await framesOf(env, repo, ids, spent);
  const found = ids.map((id) => frames.get(id) ?? null);
  if (found.some((frame) => frame !== null && !frameIsSelfContained(frame))) {
    totals.framesStepped++;
    return stateless(env, repo, call, spent);
  }
  totals.framesFast++;
  spent.cache = spent.storeReads === 0 && spent.durable === 0 ? "isolate" : "store";
  let bytes = 0;
  let answered = 0;
  for (const frame of found) {
    const size = 5 + (frame?.length ?? 0);
    if (answered > 0 && bytes + size > OBJECTS_RESPONSE_BYTES_MAX) break;
    bytes += size;
    answered++;
  }
  return new Response(encodeObjects(found.slice(0, answered)), { headers: { "content-type": BINARY_TYPE, ...costHeaders(spent) } });
}

function peeked(first: Uint8Array, reader: ReadableStreamDefaultReader<Uint8Array>): ReadableStream<Uint8Array> {
  return new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(first);
    },
    async pull(controller) {
      const { done, value } = await reader.read();
      if (done) controller.close();
      else controller.enqueue(value);
    },
    cancel(reason) {
      return reader.cancel(reason);
    },
  });
}

async function storedFrame(env: Env, repo: string, id: string, spent: Cost): Promise<BodyInit | null> {
  const held = repoCache(env, repo).get(id);
  if (held !== undefined) {
    spent.cache = "isolate";
    totals.isolateHits++;
    return frameIsSelfContained(held) ? held : null;
  }
  spent.cache = "store";
  const indexed = (await lookaside(env, repo, spent, await lanesOf(env, repo, spent), null)([id]))[0]?.[1];
  if (indexed !== undefined) {
    repoCache(env, repo).set(id, indexed);
    return frameIsSelfContained(indexed) ? indexed : null;
  }
  const object = await env.OBJECTS.get(objectKey(repo, id));
  spent.storeReads++;
  totals.objectStoreReads++;
  if (object === null) return null;
  if (object.size <= FRAME_BUFFER_BYTES_MAX) {
    const bytes = new Uint8Array(await object.arrayBuffer());
    repoCache(env, repo).set(id, bytes);
    return frameIsSelfContained(bytes) ? bytes : null;
  }
  const reader = object.body.getReader();
  const first = await reader.read();
  if (first.done || !frameIsSelfContained(first.value)) {
    await reader.cancel();
    return null;
  }
  return peeked(first.value, reader);
}

async function objectGet(request: Request, env: Env, context: ExecutionContext, repo: string, endpoint: string, id: string, spent: Cost): Promise<Response> {
  const edge = caches.default;
  const key = new Request(new URL("/" + repo + "/v1/" + endpoint + "/" + id, request.url).toString());
  const hit = await edge.match(key);
  if (hit !== undefined) {
    totals.edgeHits++;
    const headers = new Headers(hit.headers);
    headers.set("x-nv-cache", "edge");
    return new Response(hit.body, { status: hit.status, headers });
  }
  const headers = { "content-type": BINARY_TYPE, "cache-control": IMMUTABLE, etag: '"' + id.split("/")[1] + '"' };
  let body: BodyInit | null = endpoint === "frame" ? await storedFrame(env, repo, id, spent) : null;
  if (body === null) {
    const { answer } = await step(env, repo, { method: "GET", target: "/v1/" + endpoint + "/" + id, body: new Uint8Array(0) }, spent);
    if (answer.status !== 200) return toResponse(answer, costHeaders(spent));
    body = answer.body;
  }
  const response = new Response(body, { headers: { ...headers, ...costHeaders(spent) } });
  context.waitUntil(edge.put(key, response.clone()));
  return response;
}

async function immutableGet(request: Request, env: Env, context: ExecutionContext, repo: string, target: string, spent: Cost): Promise<Response> {
  const edge = caches.default;
  const key = new Request(new URL("/" + repo + target, request.url).toString());
  const hit = await edge.match(key);
  if (hit !== undefined) {
    totals.edgeHits++;
    const headers = new Headers(hit.headers);
    headers.set("x-nv-cache", "edge");
    return new Response(hit.body, { status: hit.status, headers });
  }
  spent.cache = "store";
  const { answer } = await step(env, repo, { method: "GET", target, body: new Uint8Array(0) }, spent);
  if (answer.status !== 200) return toResponse(answer, costHeaders(spent));
  const response = toResponse(answer, { ...costHeaders(spent), "cache-control": IMMUTABLE });
  context.waitUntil(edge.put(key, response.clone()));
  return response;
}

function laneStats(texts: string[]): string {
  const lines: string[] = [];
  texts.forEach((text, lane) => {
    for (const line of text.split("\n")) if (LANE_STAT.test(line)) lines.push("lane" + lane + "_" + line.slice("repo_".length));
  });
  return lines.join("\n") + "\n";
}

function edgeStats(env: Env): string {
  const held = isolateCache(env);
  const lines = Object.entries(totals).map(([key, value]) => "edge_" + key + " " + value);
  lines.push("edge_cache_objects " + held.size, "edge_cache_bytes " + held.bytesHeld);
  return lines.join("\n") + "\n";
}
