import { type Answer, type Need } from "./codec";
import { type Context, type Engine } from "./engine";
import { FETCH_PARALLEL_MAX, type ObjectCache, PUT_PARALLEL_MAX, counters, parallel } from "./objects";
import { type RefOverlay } from "./refs";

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

export function newContext(repo: string, cache: ObjectCache, refs: RefOverlay | null): Context {
  return { repo, cache, fetched: new Map(), absent: new Set(), pending: new Map(), refs, counters: counters() };
}

export function objectKey(repo: string, id: string): string {
  return repo + "/" + id;
}

export async function fetchNeeds(bucket: Bucket, context: Context, needs: Need[]): Promise<void> {
  const ids = [...new Set(needs.map((need) => need.namespace + "/" + need.hex))];
  await parallel(ids, FETCH_PARALLEL_MAX, async (id) => {
    if (context.fetched.has(id) || context.absent.has(id) || context.pending.has(id)) return;
    const object = await bucket.get(objectKey(context.repo, id));
    if (object === null) {
      context.absent.add(id);
      return;
    }
    const bytes = new Uint8Array(await object.arrayBuffer());
    context.fetched.set(id, bytes);
    context.cache.set(id, bytes);
    context.counters.fetched++;
    context.counters.fetchedBytes += bytes.length;
  });
}

export async function flush(bucket: Bucket, context: Context): Promise<void> {
  const pending = [...context.pending.values()];
  await parallel(pending, PUT_PARALLEL_MAX, async (object) => {
    await bucket.put(objectKey(context.repo, object.id), object.bytes);
    context.counters.put++;
    context.counters.putBytes += object.bytes.length;
  });
  for (const object of pending) context.cache.set(object.id, object.bytes);
  context.pending.clear();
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
