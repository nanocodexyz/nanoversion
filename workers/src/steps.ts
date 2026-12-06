import { type Answer, type Need } from "./codec";
import { type Context, type Engine } from "./engine";
import { FETCH_PARALLEL_MAX, type ObjectCache, type Pending, PUT_PARALLEL_MAX, counters, parallel } from "./objects";
import { type HostRefs } from "./refs";

export interface Bucket {
  get(key: string): Promise<{ arrayBuffer(): Promise<ArrayBuffer> } | null>;
  put(key: string, bytes: Uint8Array): Promise<unknown>;
}

export interface Call {
  method: string;
  target: string;
  body: Uint8Array;
}

export type Engines = () => Engine;

export interface Held {
  get(id: string): Uint8Array | undefined;
  has(id: string): boolean;
}

export type Lookaside = (ids: string[]) => Promise<[string, Uint8Array][]>;

const ADDRESSED = /^(blob|changeset|tree)\//;

export function newContext(repo: string, cache: ObjectCache, refs: HostRefs, inflight: Held | null = null, lookaside: Lookaside | null = null): Context {
  return { repo, cache, fetched: new Map(), absent: new Set(), pending: new Map(), inflight, index: null, lookaside, fresh: new Set(), refs, counters: counters() };
}

export function objectKey(repo: string, id: string): string {
  return repo + "/" + id;
}

export async function fetchNeeds(bucket: Bucket, context: Context, needs: Need[]): Promise<void> {
  const started = Date.now();
  const missing: string[] = [];
  let ids: string[] = [];
  for (const id of new Set(needs.map((need) => need.namespace + "/" + need.hex))) {
    if (context.fetched.has(id) || context.absent.has(id) || context.pending.has(id) || context.inflight?.has(id)) continue;
    const cached = context.cache.get(id);
    if (cached !== undefined) context.fetched.set(id, cached);
    else ids.push(id);
  }
  if (context.index !== null && ids.length > 0) {
    const indexed = new Map(await context.index(ids));
    for (const [id, bytes] of indexed) {
      context.fetched.set(id, bytes);
      context.cache.set(id, bytes);
      context.counters.fetched++;
      context.counters.fetchedBytes += bytes.length;
    }
    ids = ids.filter((id) => !indexed.has(id));
  }
  await parallel(ids, FETCH_PARALLEL_MAX, async (id) => {
    const object = await bucket.get(objectKey(context.repo, id));
    context.counters.storeReads++;
    if (object === null) {
      if (context.lookaside !== null && ADDRESSED.test(id)) missing.push(id);
      else context.absent.add(id);
      return;
    }
    const bytes = new Uint8Array(await object.arrayBuffer());
    context.fetched.set(id, bytes);
    context.cache.set(id, bytes);
    context.counters.fetched++;
    context.counters.fetchedBytes += bytes.length;
  });
  if (missing.length > 0 && context.lookaside !== null) {
    context.counters.lookasides++;
    const found = new Map(await context.lookaside(missing));
    for (const id of missing) {
      const bytes = found.get(id);
      if (bytes === undefined) {
        context.absent.add(id);
        continue;
      }
      context.fetched.set(id, bytes);
      context.cache.set(id, bytes);
    }
  }
  context.counters.storeReadMs += Date.now() - started;
}

export async function putObjects(bucket: Bucket, repo: string, objects: Pending[], counted: { put: number; putBytes: number; putMs: number }): Promise<void> {
  const started = Date.now();
  await parallel(objects, PUT_PARALLEL_MAX, async (object) => {
    await bucket.put(objectKey(repo, object.id), object.bytes);
    counted.put++;
    counted.putBytes += object.bytes.length;
  });
  counted.putMs += Date.now() - started;
}

export async function flush(bucket: Bucket, context: Context): Promise<Pending[]> {
  const pending = [...context.pending.values()];
  await putObjects(bucket, context.repo, pending, context.counters);
  for (const object of pending) context.cache.set(object.id, object.bytes);
  context.pending.clear();
  return pending;
}

export async function run(engines: Engines, bucket: Bucket, context: Context, call: Call): Promise<Answer> {
  for (let round = 0; ; round++) {
    const outcome = engines().step(context, round, call.method, call.target, call.body);
    if (outcome.kind === "response") return outcome.answer;
    context.counters.rounds++;
    await fetchNeeds(bucket, context, outcome.needs);
  }
}

export function unavailable(engines: Engines, message: string): Answer {
  const outcome = engines().unavailable(message);
  if (outcome.kind !== "response") throw new Error("unavailable is a response");
  return outcome.answer;
}
