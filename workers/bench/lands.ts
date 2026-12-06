import { readFileSync } from "node:fs";
import { decodeCommitted } from "../src/codec";
import { Combiner } from "../src/combiner";
import { Engine } from "../src/engine";
import { ObjectCache, type Pending } from "../src/objects";
import { encodePack } from "../src/pack";
import { DictionaryRef } from "../src/refs";
import { type Bucket, flush, newContext, run } from "../src/steps";

const COMMIT_PATH = "/v1/edge/commit";
const LATENCY_MS = Number(process.env.LATENCY_MS ?? 0);
const HAND_OFF = process.env.HAND_OFF !== "0";

function delay(): Promise<void> {
  return LATENCY_MS > 0 ? new Promise((resolve) => setTimeout(resolve, LATENCY_MS)) : Promise.resolve();
}

const SEED_FILES = 1000;
const AGENT_FILES = 8;
const CACHE_BYTES_MAX = 64 * 1024 * 1024;
const HASH_BYTES = 32;
const encoder = new TextEncoder();

class MemoryBucket implements Bucket {
  readonly objects = new Map<string, Uint8Array>();
  puts = 0;
  readonly reads = new Map<string, number>();
  async get(key: string): Promise<{ arrayBuffer(): Promise<ArrayBuffer> } | null> {
    const found = this.objects.get(key);
    const kind = key.split("/")[1] + (found === undefined ? "-absent" : "");
    this.reads.set(kind, (this.reads.get(kind) ?? 0) + 1);
    await delay();
    if (found === undefined) return null;
    return { arrayBuffer: async () => found.slice().buffer };
  }
  readonly kinds = new Map<string, [number, number]>();
  async put(key: string, bytes: Uint8Array): Promise<unknown> {
    this.puts++;
    const kind = key.split("/")[1];
    const [count, total] = this.kinds.get(kind) ?? [0, 0];
    this.kinds.set(kind, [count + 1, total + bytes.length]);
    await delay();
    this.objects.set(key, bytes);
    return null;
  }
}

class Bytes {
  private parts: Uint8Array[] = [];
  u8(value: number): void {
    this.parts.push(Uint8Array.of(value));
  }
  u32(value: number): void {
    const out = new Uint8Array(4);
    new DataView(out.buffer).setUint32(0, value, true);
    this.parts.push(out);
  }
  u64(value: number): void {
    const out = new Uint8Array(8);
    new DataView(out.buffer).setBigUint64(0, BigInt(value), true);
    this.parts.push(out);
  }
  bytes(value: Uint8Array): void {
    this.u32(value.length);
    this.parts.push(value);
  }
  str(value: string): void {
    this.bytes(encoder.encode(value));
  }
  raw(value: Uint8Array): void {
    this.parts.push(value);
  }
  finish(): Uint8Array {
    const out = new Uint8Array(this.parts.reduce((total, part) => total + part.length, 0));
    let offset = 0;
    for (const part of this.parts) {
      out.set(part, offset);
      offset += part.length;
    }
    return out;
  }
}

function write(parent: Uint8Array | undefined, message: string, edits: [string, string][]): Uint8Array {
  const out = new Bytes();
  if (parent === undefined) {
    out.u8(0);
  } else {
    out.u8(1);
    out.raw(parent);
  }
  out.str("bench");
  out.str(message);
  out.u64(1_700_000_000_000);
  out.u32(edits.length);
  for (const [path, content] of edits) {
    out.str(path);
    out.u8(1);
    out.str(content);
  }
  out.u8(1);
  out.str("main");
  return out.finish();
}

function lines(prefix: string, count: number): string {
  return Array.from({ length: count }, (_, line) => prefix + " line " + line + "\n").join("");
}

async function main(): Promise<void> {
  const agents = Number(process.argv[2] ?? 128);
  const landsPerAgent = Number(process.argv[3] ?? 20);
  const module = new WebAssembly.Module(readFileSync(new URL("../build/nanoversion.wasm", import.meta.url)));
  const durable = new Engine(module);
  const isolate = new Engine(module);
  const bucket = new MemoryBucket();
  const refs = new Map<string, Uint8Array>();
  let packSequence = 0;
  const index = new Map<string, Uint8Array>();
  const storage = {
    writePack: async (objects: Pending[]): Promise<void> => {
      const { bytes, offsets } = encodePack(objects);
      await bucket.put("bench/packs/" + packSequence++, bytes);
      objects.forEach((object, position) => index.set(object.id, bytes.subarray(offsets[position], offsets[position] + object.bytes.length)));
    },
    readIndexed: async (ids: string[]): Promise<[string, Uint8Array][]> => {
      const found = ids.flatMap((id): [string, Uint8Array][] => (index.has(id) ? [[id, index.get(id)!]] : []));
      if (found.length > 0) await delay();
      return found;
    },
    publish: (): void => {},
    warm: (): void => {},
    mirror: (): void => {},
  };
  const combiner = new Combiner(() => durable, bucket, storage, refs, new ObjectCache(CACHE_BYTES_MAX), "bench");
  const isolateCache = new ObjectCache(CACHE_BYTES_MAX);
  let isolateMs = 0;
  let landedSeeds = 0;
  const phases = { commitMs: 0, flushMs: 0, landMs: 0 };
  const writeAndLand = async (body: Uint8Array) => {
    const context = newContext("bench", isolateCache, new DictionaryRef(combiner.dictionary() ?? undefined));
    context.index = async (ids) => {
      const found = ids.flatMap((wanted): [string, Uint8Array][] => {
        const bytes = combiner.object(wanted) ?? index.get(wanted);
        return bytes === undefined ? [] : [[wanted, bytes]];
      });
      await delay();
      return found;
    };
    let mark = performance.now();
    const committed = await run(() => isolate, bucket, context, { method: "POST", target: COMMIT_PATH, body });
    phases.commitMs += performance.now() - mark;
    isolateMs += context.counters.stepMs;
    if (committed.status !== 200) return committed;
    const { hex, ref } = decodeCommitted(committed.body);
    const id = "changeset/" + hex;
    const seed = context.pending.get(id)!.bytes;
    mark = performance.now();
    const written = HAND_OFF ? [...context.pending.values()] : await flush(bucket, context);
    phases.flushMs += performance.now() - mark;
    mark = performance.now();
    if (combiner.dictionary() === null) combiner.sample(written.filter((object) => object.id.startsWith("blob/")).map((object) => [object.id, object.bytes.length]));
    const seeds = HAND_OFF ? written : [{ id, bytes: seed }];
    const landed = await combiner.submit({ method: "POST", target: "/v1/land/" + encodeURIComponent(ref) + "/" + hex, body: new Uint8Array(0) }, seeds);
    phases.landMs += performance.now() - mark;
    if (landed.status !== 200) return landed;
    const landedId = "changeset/" + Buffer.from(landed.body.subarray(1, 1 + HASH_BYTES)).toString("hex");
    const landedBytes = combiner.object(landedId);
    if (landedBytes !== undefined) {
      isolateCache.set(landedId, landedBytes);
      landedSeeds++;
    }
    const body2 = new Uint8Array(HASH_BYTES + 1 + landed.body.length);
    body2.set(Buffer.from(hex, "hex"), 0);
    body2[HASH_BYTES] = 1;
    body2.set(landed.body, HASH_BYTES + 1);
    return { status: 200, headers: [], body: body2 };
  };
  const seed: [string, string][] = Array.from({ length: SEED_FILES }, (_, file) => {
    const path = "src/d" + (file % 50) + "/f" + file + ".txt";
    return [path, lines(path, 20)];
  });
  const seeded = await writeAndLand(write(undefined, "seed", seed));
  if (seeded.status !== 200) throw new Error("seed failed " + seeded.status);
  await combiner.settled();
  const putsBefore = bucket.puts;
  const totalsBefore = { ...combiner.totals };
  isolateMs = 0;
  let rebased = 0;
  let refused = 0;
  const started = performance.now();
  await Promise.all(
    Array.from({ length: agents }, async (_, agent) => {
      let base = refs.get("main");
      for (let land = 0; land < landsPerAgent; land++) {
        const file = "src/d" + (agent % 50) + "/f" + agent + ".txt";
        const edits: [string, string][] = [
          [file, lines(file, 20).replace(" line 3\n", " line 3 by agent " + agent + " land " + land + "\n")],
          ["agents/a" + agent + "/l" + (land % AGENT_FILES) + ".txt", "agent " + agent + " land " + land + "\n"],
        ];
        const answer = await writeAndLand(write(base, "a" + agent + " l" + land, edits));
        if (answer.status !== 200) {
          refused++;
          continue;
        }
        if (answer.body[HASH_BYTES + 1 + 1 + HASH_BYTES + 1 + HASH_BYTES] === 1) rebased++;
        base = answer.body.slice(HASH_BYTES + 2, HASH_BYTES + 2 + HASH_BYTES);
      }
    }),
  );
  const elapsed = performance.now() - started;
  await combiner.settled();

  const lands = agents * landsPerAgent;
  const batches = combiner.totals.batches - totalsBefore.batches;
  const computeMs = combiner.totals.stepMs - totalsBefore.stepMs;
  const report = {
    agents,
    lands,
    refused,
    rebased,
    elapsedMs: Math.round(elapsed),
    landsPerSecond: Math.round((lands * 1000) / elapsed),
    durableLandsPerSecond: Math.round((lands * 1000) / computeMs),
    durableMicrosecondsPerLand: Math.round((computeMs * 1000) / lands),
    isolateMicrosecondsPerLand: Math.round((isolateMs * 1000) / lands),
    batches,
    callsPerBatch: Number((lands / batches).toFixed(1)),
    batchMax: combiner.totals.batchMax,
    pipelinedMax: combiner.totals.pipelinedMax,
    storeRounds: combiner.totals.rounds - totalsBefore.rounds,
    storePutsPerLand: Number(((bucket.puts - putsBefore) / lands).toFixed(2)),
    packObjectsPerLand: Number(((combiner.totals.packObjects - totalsBefore.packObjects) / lands).toFixed(1)),
    packBytesPerLand: Math.round((combiner.totals.putBytes - totalsBefore.putBytes) / lands),
    dictionary: combiner.dictionary() !== null,
    failedBatches: combiner.totals.failedBatches,
    batchMilliseconds: { commitWait: Math.round((combiner.totals.commitWaitMs - totalsBefore.commitWaitMs) / batches), put: Math.round((combiner.totals.putMs - totalsBefore.putMs) / batches) },
    agentMillisecondsPerLand: { commit: Math.round(phases.commitMs / lands), flush: Math.round(phases.flushMs / lands), land: Math.round(phases.landMs / lands) },
  };
  console.log(JSON.stringify(report));
  if (process.env.KINDS) console.log(JSON.stringify([...bucket.reads]));
  if (process.env.KINDS) console.log(JSON.stringify([...bucket.kinds].map(([kind, [count, total]]) => [kind, (count / lands).toFixed(2), Math.round(total / lands)])));
}

await main();
