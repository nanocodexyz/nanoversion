import { type Answer, BINARY_TYPE, WRITES_BATCH_MAX, decodeWants, decodeWriteBatchRequest, encodeObjects, encodeWants, encodeWriteBatchResponse, frameIsSelfContained, isObjectPath } from "./codec";
import { TRAIN_BYTES_PATH } from "./combiner";
import { type CacheView, ObjectCache, FETCH_PARALLEL_MAX, counters, parallel } from "./objects";
import { DictionaryRef } from "./refs";
import { type Env, dropEngine, engines, route, scratchEngines, toResponse } from "./serve";
import { type Call, type Lookaside, flush, newContext, objectKey, run, unavailable } from "./steps";

import { authorize, encodeAuthorize } from "./auth";
import { type CheckoutDeps, checkoutImmutable, checkoutObject, checkoutStats } from "./checkout";
import { WS_HINT_HEADER, WS_LANES_HEADER, WS_LANE_HEADER, WS_WRITE_PATH } from "./repo";
import { LANES_MAX, laneCount, laneName, laneOf, mergeRefLists, refOfTarget, scopeOf, sumStats } from "./lanes";
import { handleGit } from "./git";
import { handleInstall } from "./install";
import { handleUi } from "./ui/api";
import { handlePage } from "./ui/pages";
import { writeLandRef } from "./ui/wire";
import { LANE_HEADER, SERVER_TIMING_HEADER, serverTiming } from "./timing";

export { RepoObject } from "./repo";
export { HubObject } from "./ui/hub";

const IMMUTABLE = "public, max-age=31536000, immutable";
const SEED_LANE_CACHE_CONTROL = "public, max-age=60";
const LOOKASIDE_RETRY_MAX = 3;
const LOOKASIDE_RETRY_BASE_MS = 15;
const LOOKASIDE_CONCURRENCY = 16;
const DICTIONARY_RECHECK_MS = 5_000;
const OBJECTS_WANTS_MAX = 4096;
const OBJECTS_RESPONSE_BYTES_MAX = 32 * 1024 * 1024;
const FRAME_BUFFER_BYTES_MAX = 1024 * 1024;
const LANE_STAT = /^repo_(land_|rpc_|calls |batches |storeReads |storeReadMs |siblingReads |lookasides |computeMs )/;
const REPO_ENDPOINTS: Record<string, Set<string>> = {
  GET: new Set(["ref", "refs"]),
  POST: new Set(["land", "ref"]),
};
const DERIVED_LOCAL_ONLY = /^derived-4\//;
const DERIVED_NO_FANOUT = /^derived-[1234]\//;

let cache: ObjectCache | null = null;
const laneCounts = new Map<string, number>();
const laneAsks = new Map<string, Promise<number>>();
const lastHitLanes = new Map<string, number>();
const seedLanes = new Map<string, number>();
const dictionaries = new Map<string, { hash: Uint8Array | undefined; checkedMs: number }>();
const totals = { ...counters(), lookasides: 0, requests: 0, edgeHits: 0, isolateHits: 0, objectStoreReads: 0, durableCalls: 0, framesFast: 0, framesStepped: 0, trained: 0, trainMs: 0 };

interface Cost {
  durable: number;
  storeReads: number;
  storeWrites: number;
  cache: string;
  startedMs: number;
  origin: string;
  timing?: string;
  lane?: number;
  background(work: Promise<unknown>): void;
}

function cost(context: ExecutionContext, origin: string): Cost {
  return { durable: 0, storeReads: 0, storeWrites: 0, cache: "", startedMs: performance.now(), origin, background: (work) => context.waitUntil(work) };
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
    asked = (async () => {
      const edge = caches.default;
      const key = new Request(new URL("/" + repo + "/_nv_lanes", spent.origin).toString());
      const hit = await edge.match(key);
      if (hit !== undefined) {
        const cached = Number(await hit.text());
        if (Number.isInteger(cached) && cached >= 1 && cached <= LANES_MAX) return cached;
      }
      spent.durable++;
      totals.durableCalls++;
      const lanes = await laneStub(env, repo, 0).lanes(repo, laneCount(env.LANES));
      spent.background(edge.put(key, new Response(String(lanes), { headers: { "cache-control": IMMUTABLE } })));
      return lanes;
    })();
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

function seedLaneKey(repo: string, origin: string): Request {
  return new Request(new URL("/" + repo + "/_nv_seed_lane", origin).toString());
}

function recordSeedLane(repo: string, lane: number, spent: Cost): void {
  seedLanes.set(repo, lane);
  spent.background(
    caches.default
      .put(seedLaneKey(repo, spent.origin), new Response(String(lane), { headers: { "cache-control": SEED_LANE_CACHE_CONTROL } }))
      .catch(() => {}),
  );
}

async function seedLaneOf(repo: string, lanes: number, spent: Cost): Promise<number | undefined> {
  const known = seedLanes.get(repo);
  if (known !== undefined && known < lanes) return known;
  try {
    const hit = await caches.default.match(seedLaneKey(repo, spent.origin));
    if (hit !== undefined) {
      const cached = Number(await hit.text());
      if (Number.isInteger(cached) && cached >= 0 && cached < lanes) {
        seedLanes.set(repo, cached);
        return cached;
      }
    }
  } catch {}
  return undefined;
}

function lookaside(env: Env, repo: string, spent: Cost, lanes: number, preferred: number | null): Lookaside {
  const ask = async (lane: number, ids: string[]): Promise<[string, Uint8Array][]> => {
    for (let attempt = 0; attempt < LOOKASIDE_RETRY_MAX; attempt++) {
      try {
        spent.durable++;
        totals.durableCalls++;
        totals.lookasides++;
        return (await laneStub(env, repo, lane).objects(scopeOf(repo, lanes, lane), ids, true)) as [string, Uint8Array][];
      } catch (error) {
        if (attempt + 1 < LOOKASIDE_RETRY_MAX) {
          const delayMs = LOOKASIDE_RETRY_BASE_MS * (1 << attempt) + Math.floor(Math.random() * LOOKASIDE_RETRY_BASE_MS);
          await new Promise((resolve) => setTimeout(resolve, delayMs));
        } else {
          console.error("lookaside read from lane " + lane + " failed: " + String(error));
        }
      }
    }
    return [];
  };
  return async (ids) => {
    const found: [string, Uint8Array][] = [];
    const have = new Set<string>();
    let rest = ids.filter((id) => !DERIVED_LOCAL_ONLY.test(id));
    if (rest.length === 0) return found;
    const tried = new Set<number>();
    const accept = (lane: number, answer: [string, Uint8Array][]): void => {
      if (answer.length === 0) return;
      lastHitLanes.set(repo, lane);
      for (const [id, bytes] of answer) {
        if (have.has(id)) continue;
        have.add(id);
        found.push([id, bytes]);
      }
      rest = rest.filter((id) => !have.has(id));
    };
    const needsFanout = (): boolean => rest.some((id) => !DERIVED_NO_FANOUT.test(id));
    const tryLane = async (lane: number): Promise<void> => {
      if (tried.has(lane) || rest.length === 0) return;
      tried.add(lane);
      accept(lane, await ask(lane, rest));
    };
    if (preferred !== null) await tryLane(preferred);
    const hinted = lastHitLanes.get(repo);
    if (hinted !== undefined && rest.length > 0) await tryLane(hinted);
    const seeded = await seedLaneOf(repo, lanes, spent);
    if (seeded !== undefined && rest.length > 0) await tryLane(seeded);
    if (rest.length > 0) await tryLane(laneOf("main", lanes));
    if (rest.some((id) => id.startsWith("derived-200/"))) await tryLane(0);
    if (lanes === 1 || rest.length === 0 || !needsFanout()) return found;
    const others = Array.from({ length: lanes }, (_, lane) => lane).filter((lane) => !tried.has(lane));
    if (others.length === 0) return found;
    await new Promise<void>((resolve) => {
      let nextIndex = 0;
      let active = 0;
      let settled = false;
      const finish = (): void => {
        if (settled) return;
        settled = true;
        resolve();
      };
      const pump = (): void => {
        while (!settled && active < LOOKASIDE_CONCURRENCY && nextIndex < others.length) {
          const lane = others[nextIndex++];
          const wanted = rest;
          active++;
          void ask(lane, wanted)
            .then((answer) => {
              if (!settled && answer.length > 0) {
                accept(lane, answer);
                if (rest.length === 0 || !needsFanout()) finish();
              }
            })
            .finally(() => {
              active--;
              if (settled) return;
              if (nextIndex < others.length && needsFanout()) pump();
              else if (active === 0) finish();
            });
        }
        if (!settled && active === 0) finish();
      };
      pump();
    });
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
  if (answered.train !== null) spent.background(trainFor(env, repo, lanes, spent.origin, answered.train));
  const learned = dictionaries.get(repo)?.hash;
  dictionaries.set(repo, { hash: hash ?? learned, checkedMs: Date.now() });
}

async function trainFor(env: Env, repo: string, lanes: number, origin: string, ids: string[]): Promise<void> {
  const spent: Cost = { durable: 0, storeReads: 0, storeWrites: 0, cache: "", startedMs: performance.now(), origin, background: () => {} };
  const context = newContext(repo, repoCache(env, repo), new DictionaryRef(undefined));
  context.index = lookaside(env, repo, spent, lanes, null);
  const started = Date.now();
  try {
    const answer = await run(scratchEngines(), env.OBJECTS, context, { method: "POST", target: TRAIN_BYTES_PATH, body: encodeWants(ids) });
    if (answer.status !== 200 || answer.body.length === 0) return;
    await laneStub(env, repo, 0).adopt(scopeOf(repo, lanes, 0), answer.body);
    totals.trained++;
    totals.trainMs += Date.now() - started;
  } catch (error) {
    console.error("training a dictionary for " + repo + " failed: " + String(error));
  }
}

function learnDictionary(repo: string, hash: Uint8Array | null): void {
  if (hash !== null) dictionaries.set(repo, { hash, checkedMs: Date.now() });
}

const worker = {
  async fetch(request: Request, env: Env, context: ExecutionContext): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname === "/install.sh") return handleInstall(request);
    if (url.pathname.startsWith("/api/")) return handleUi(request, env, context, (inner) => worker.fetch(inner, env, context));
    const gitResponse = await handleGit(request, env, context, (inner) => worker.fetch(inner, env, context));
    if (gitResponse !== null) return gitResponse;
    const routed = route(url.pathname);
    if (routed === null) {
      if (request.method === "GET" || request.method === "HEAD") return handlePage(request, env, context, (inner) => worker.fetch(inner, env, context));
      return new Response("no route: use /v1/... or /<repo>/v1/...", { status: 404 });
    }
    totals.requests++;
    const endpoint = routed.path.split("/")[2] ?? "";
    if (endpoint === "edge") return new Response("internal endpoint", { status: 404 });
    const spent = cost(context, url.origin);
    if (routed.path === WS_WRITE_PATH) return wsUpgrade(request, url, env, routed.repo, spent);
    if (request.method === "POST" && routed.path === "/v1/writes") return writesPost(request, env, routed.repo, spent);
    const refused = await authorize(engines(), env.NV_AUTH_KEYS, routed.repo, request, routed.path + url.search, endpoint);
    if (refused !== null) return refused;
    const target = routed.path + url.search;
    if (request.method === "GET") {
      if (endpoint === "object" || endpoint === "frame") {
        const [, , , namespace, hex] = routed.path.split("/");
        if (isObjectPath(namespace, hex)) return checkoutObject(request, context, routed.repo, endpoint, namespace + "/" + hex, checkoutDeps(env, spent));
      }
      if (endpoint === "pack" || endpoint === "root-tree") return checkoutImmutable(request, context, routed.repo, target, checkoutDeps(env, spent));
    }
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
  let landsOn: string | null = null;
  try {
    landsOn = writeLandRef(call.body);
  } catch {
    return stateless(env, repo, call, spent);
  }
  if (landsOn === null) return stateless(env, repo, call, spent);
  const lanes = await lanesOf(env, repo, spent);
  const prepared = performance.now();
  const lane = laneOf(landsOn, lanes);
  let hint: number | undefined;
  if (call.body[0] === 0) {
    recordSeedLane(repo, lane, spent);
    hint = lane;
  } else {
    hint = await seedLaneOf(repo, lanes, spent);
  }
  spent.durable++;
  totals.durableCalls++;
  const handed = performance.now();
  const written = await laneStub(env, repo, lane).write(scopeOf(repo, lanes, lane, hint), call.body);
  const answered = performance.now();
  const timing = written.timing;
  const phases: Record<string, number> = {
    isolate: answered - spent.startedMs,
    admit: begun - spent.startedMs,
    prepare: prepared - begun,
    land: answered - handed,
  };
  if (timing !== null) Object.assign(phases, { queue: timing.queueMs, compute: timing.computeMs, durable: timing.durableMs, rpc: Math.max(0, answered - handed - timing.durableMs), batch: timing.batch });
  spent.timing = serverTiming(phases);
  spent.lane = lane;
  learnDictionary(repo, written.dictionary);
  if (written.train !== null) spent.background(trainFor(env, repo, lanes, spent.origin, written.train));
  return toResponse(written.answer, costHeaders(spent));
}

async function wsUpgrade(request: Request, url: URL, env: Env, repo: string, spent: Cost): Promise<Response> {
  if (request.method !== "GET") return new Response("method not allowed", { status: 405 });
  if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") return new Response("want a WebSocket upgrade", { status: 426 });
  const ref = url.searchParams.get("ref");
  const laneParam = url.searchParams.get("lane");
  if (ref === null && laneParam === null) return new Response("ws requires ?ref=<name> or ?lane=<n>", { status: 400 });
  if (env.NV_AUTH_KEYS !== undefined && env.NV_AUTH_KEYS !== "") {
    const authTarget = ref !== null ? "/v1/land/" + encodeURIComponent(ref) + "/" + "0".repeat(64) : "/v1/commit";
    const input = encodeAuthorize(env.NV_AUTH_KEYS, repo, Date.now() / 1000, request.headers.get("authorization") ?? "", "POST", authTarget, new Uint8Array(0));
    const refused = engines().authorize(input);
    if (refused !== null) return new Response(refused.body, { status: refused.status, headers: refused.headers });
  }
  const lanes = await lanesOf(env, repo, spent);
  let lane: number;
  if (ref !== null) {
    lane = laneOf(ref, lanes);
  } else {
    lane = Number(laneParam);
    if (!Number.isInteger(lane) || lane < 0 || lane >= lanes) return new Response("invalid lane", { status: 400 });
  }
  const hintParam = url.searchParams.get("hint");
  let hint: number | undefined;
  if (hintParam !== null) {
    const parsed = Number(hintParam);
    if (Number.isInteger(parsed) && parsed >= 0 && parsed < lanes) hint = parsed;
  }
  if (hint === undefined) hint = await seedLaneOf(repo, lanes, spent);
  const headers = new Headers(request.headers);
  headers.set(WS_LANES_HEADER, String(lanes));
  headers.set(WS_LANE_HEADER, String(lane));
  if (hint !== undefined) headers.set(WS_HINT_HEADER, String(hint));
  const forwarded = new Request(new URL("/" + repo + WS_WRITE_PATH + url.search, url.origin).toString(), { method: "GET", headers });
  spent.durable++;
  totals.durableCalls++;
  return laneStub(env, repo, lane).fetch(forwarded);
}

async function writesPost(request: Request, env: Env, repo: string, spent: Cost): Promise<Response> {
  const begun = performance.now();
  const raw = new Uint8Array(await request.arrayBuffer());
  const bodies = decodeWriteBatchRequest(raw, WRITES_BATCH_MAX);
  if (bodies === null) {
    if (env.NV_AUTH_KEYS !== undefined && env.NV_AUTH_KEYS !== "") {
      const refused = engines().authorize(encodeAuthorize(env.NV_AUTH_KEYS, repo, Date.now() / 1000, request.headers.get("authorization") ?? "", "POST", "/v1/commit", new Uint8Array(0)));
      if (refused !== null) return new Response(refused.body, { status: refused.status, headers: refused.headers });
    }
    return new Response("invalid write batch", { status: 400 });
  }
  if (env.NV_AUTH_KEYS !== undefined && env.NV_AUTH_KEYS !== "") {
    const authHeader = request.headers.get("authorization") ?? "";
    const nowS = Date.now() / 1000;
    if (bodies.length === 0) {
      const refused = engines().authorize(encodeAuthorize(env.NV_AUTH_KEYS, repo, nowS, authHeader, "POST", "/v1/commit", new Uint8Array(0)));
      if (refused !== null) return new Response(refused.body, { status: refused.status, headers: refused.headers });
    } else {
      for (const body of bodies) {
        const refused = engines().authorize(encodeAuthorize(env.NV_AUTH_KEYS, repo, nowS, authHeader, "POST", "/v1/write", body));
        if (refused !== null) return new Response(refused.body, { status: refused.status, headers: refused.headers });
      }
    }
  }
  if (bodies.length === 0) {
    return new Response(encodeWriteBatchResponse([]), { status: 200, headers: { "content-type": BINARY_TYPE, ...costHeaders(spent) } });
  }
  const lanes = await lanesOf(env, repo, spent);
  const prepared = performance.now();
  const answers: { status: number; body: Uint8Array }[] = new Array(bodies.length);
  const byLane = new Map<number, { index: number; body: Uint8Array }[]>();
  const unlanded: { index: number; body: Uint8Array }[] = [];
  for (let index = 0; index < bodies.length; index++) {
    const body = bodies[index];
    let landsOn: string | null = null;
    try {
      landsOn = writeLandRef(body);
    } catch {}
    if (landsOn === null) {
      unlanded.push({ index, body });
      continue;
    }
    const lane = laneOf(landsOn, lanes);
    const group = byLane.get(lane);
    if (group === undefined) byLane.set(lane, [{ index, body }]);
    else group.push({ index, body });
  }
  spent.durable += byLane.size;
  totals.durableCalls += byLane.size;
  const handed = performance.now();
  let maxQueue = 0;
  let maxCompute = 0;
  let maxDurable = 0;
  let maxBatch = 0;
  let hasTiming = false;
  for (const [lane, items] of byLane) {
    if (items.some((item) => item.body[0] === 0)) recordSeedLane(repo, lane, spent);
  }
  const batchHint = await seedLaneOf(repo, lanes, spent);
  await Promise.all([
    ...[...byLane].map(async ([lane, items]) => {
      const written = await laneStub(env, repo, lane).writeBatchRpc(
        scopeOf(repo, lanes, lane, batchHint),
        items.map((item) => item.body),
      );
      for (let i = 0; i < items.length; i++) answers[items[i].index] = { status: written.answers[i].status, body: written.answers[i].body };
      learnDictionary(repo, written.dictionary);
      if (written.train !== null) spent.background(trainFor(env, repo, lanes, spent.origin, written.train));
      for (const timing of written.timings) {
        if (timing === null) continue;
        hasTiming = true;
        maxQueue = Math.max(maxQueue, timing.queueMs);
        maxCompute = Math.max(maxCompute, timing.computeMs);
        maxDurable = Math.max(maxDurable, timing.durableMs);
        maxBatch = Math.max(maxBatch, timing.batch);
      }
    }),
    ...unlanded.map(async ({ index, body }) => {
      const { answer } = await step(env, repo, { method: "POST", target: "/v1/write", body }, spent);
      answers[index] = { status: answer.status, body: answer.body };
    }),
  ]);
  const answered = performance.now();
  const phases: Record<string, number> = {
    isolate: answered - spent.startedMs,
    admit: begun - spent.startedMs,
    prepare: prepared - begun,
    land: answered - handed,
  };
  if (hasTiming) Object.assign(phases, { queue: maxQueue, compute: maxCompute, durable: maxDurable, rpc: Math.max(0, answered - handed - maxDurable), batch: maxBatch });
  spent.timing = serverTiming(phases);
  if (byLane.size === 1) spent.lane = [...byLane.keys()][0];
  return new Response(encodeWriteBatchResponse(answers), { status: 200, headers: { "content-type": BINARY_TYPE, ...costHeaders(spent) } });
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

function checkoutDeps(env: Env, spent: Cost): CheckoutDeps {
  return {
    step: async (repo, target) => (await step(env, repo, { method: "GET", target, body: new Uint8Array(0) }, spent)).answer,
    storedFrame: (repo, id) => storedFrame(env, repo, id, spent),
    costHeaders: () => costHeaders(spent),
    cacheTier: () => spent.cache,
    setCacheTier: (tier) => {
      spent.cache = tier;
    },
    recordEdgeHit: () => {
      totals.edgeHits++;
    },
  };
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
  lines.push("edge_cache_objects " + held.size, "edge_cache_bytes " + held.bytesHeld, ...checkoutStats());
  return lines.join("\n") + "\n";
}
