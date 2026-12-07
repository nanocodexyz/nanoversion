import { type Answer, type Need, toHex } from "./codec";
import { type Context, type Engine } from "./engine";
import { type CacheView, FETCH_PARALLEL_MAX, type Pending, PUT_PARALLEL_MAX, counters, parallel } from "./objects";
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


export function newContext(repo: string, cache: CacheView, refs: HostRefs, inflight: Held | null = null): Context {
  return { repo, cache, fetched: new Map(), absent: new Set(), pending: new Map(), inflight, index: null, fresh: new Set(), refs, counters: counters() };
}

export function objectKey(repo: string, id: string): string {
  return repo + "/" + id;
}

const FRAME_MAGIC = 0xf7;
const FRAME_FLAG_DICTIONARY = 2;
const FRAME_FLAG_BASE = 4;
const FRAME_VARINT_BYTES_MAX = 10;
const FRAME_DICTIONARY_ID_BYTES = 8;
const FRAME_HASH_BYTES = 32;
const DELTA_HOPS_MAX = 255;
const RECOMPUTABLE = /^derived-[123]\//;

export function frameBase(id: string, bytes: Uint8Array): string | null {
  if (bytes.length < 2 || bytes[0] !== FRAME_MAGIC || (bytes[1] & FRAME_FLAG_BASE) === 0) return null;
  let offset = 2;
  for (let index = 0; ; index++) {
    if (index >= FRAME_VARINT_BYTES_MAX || offset >= bytes.length) return null;
    if ((bytes[offset++] & 0x80) === 0) break;
  }
  if ((bytes[1] & FRAME_FLAG_DICTIONARY) !== 0) offset += FRAME_DICTIONARY_ID_BYTES;
  if (offset + FRAME_HASH_BYTES + 1 > bytes.length || bytes[offset + FRAME_HASH_BYTES] === 0) return null;
  return id.slice(0, id.indexOf("/") + 1) + toHex(bytes.subarray(offset, offset + FRAME_HASH_BYTES));
}

function held(context: Context, id: string): boolean {
  return context.fetched.has(id) || context.absent.has(id) || context.pending.has(id) || (context.inflight?.has(id) ?? false);
}

export async function fetchNeeds(bucket: Bucket, context: Context, needs: Need[]): Promise<void> {
  const started = Date.now();
  let stored = await fetchIds(bucket, context, new Set(needs.map((need) => need.namespace + "/" + need.hex)), true);
  for (let hop = 0; hop < DELTA_HOPS_MAX && stored.length > 0; hop++) {
    const wanted = new Set<string>();
    for (const [id, bytes] of stored) {
      const base = frameBase(id, bytes);
      if (base !== null && !held(context, base) && context.cache.get(base) === undefined) wanted.add(base);
    }
    if (wanted.size === 0) break;
    stored = await fetchIds(bucket, context, wanted, context.index === null);
    context.counters.chased += stored.length;
  }
  context.counters.storeReadMs += Date.now() - started;
}

async function fetchIds(bucket: Bucket, context: Context, wanted: Set<string>, loose: boolean): Promise<[string, Uint8Array][]> {
  const known: [string, Uint8Array][] = [];
  let ids: string[] = [];
  for (const id of wanted) {
    if (held(context, id)) continue;
    const cached = context.cache.get(id);
    if (cached !== undefined) context.fetched.set(id, cached);
    else ids.push(id);
  }
  if (context.index !== null && ids.length > 0) {
    context.counters.lookasides++;
    const indexed = new Map(await context.index(ids));
    for (const [id, bytes] of indexed) {
      if (held(context, id) || context.cache.get(id) !== undefined) continue;
      context.fetched.set(id, bytes);
      context.cache.set(id, bytes);
      context.counters.fetched++;
      context.counters.fetchedBytes += bytes.length;
      known.push([id, bytes]);
    }
    ids = ids.filter((id) => !indexed.has(id));
    for (const id of ids) if (RECOMPUTABLE.test(id)) context.absent.add(id);
    ids = ids.filter((id) => !RECOMPUTABLE.test(id));
  }
  if (!loose) return known;
  await parallel(ids, FETCH_PARALLEL_MAX, async (id) => {
    const object = await bucket.get(objectKey(context.repo, id));
    context.counters.storeReads++;
    if (object === null) {
      context.absent.add(id);
      return;
    }
    const bytes = new Uint8Array(await object.arrayBuffer());
    context.fetched.set(id, bytes);
    context.cache.set(id, bytes);
    context.counters.fetched++;
    context.counters.fetchedBytes += bytes.length;
    known.push([id, bytes]);
  });
  return known;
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
