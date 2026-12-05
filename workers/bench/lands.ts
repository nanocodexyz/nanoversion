import { readFileSync } from "node:fs";
import { Combiner } from "../src/combiner";
import { Engine } from "../src/engine";
import { ObjectCache } from "../src/objects";
import { type Bucket } from "../src/steps";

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
    if (found === undefined) return null;
    return { arrayBuffer: async () => found.slice().buffer };
  }
  readonly kinds = new Map<string, [number, number]>();
  async put(key: string, bytes: Uint8Array): Promise<unknown> {
    this.puts++;
    const kind = key.split("/")[1];
    const [count, total] = this.kinds.get(kind) ?? [0, 0];
    this.kinds.set(kind, [count + 1, total + bytes.length]);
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
  const engine = new Engine(module);
  const bucket = new MemoryBucket();
  const refs = new Map<string, Uint8Array>();
  const storage = { put: async (): Promise<void> => {} };
  const combiner = new Combiner(() => engine, bucket, storage, refs, new ObjectCache(CACHE_BYTES_MAX), "bench");
  const seed: [string, string][] = Array.from({ length: SEED_FILES }, (_, file) => {
    const path = "src/d" + (file % 50) + "/f" + file + ".txt";
    return [path, lines(path, 20)];
  });
  const seeded = await combiner.submit({ method: "POST", target: "/v1/write", body: write(undefined, "seed", seed) });
  if (seeded.status !== 200) throw new Error("seed failed " + seeded.status);
  const putsBefore = bucket.puts;
  const totalsBefore = { ...combiner.totals };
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
        const answer = await combiner.submit({ method: "POST", target: "/v1/write", body: write(base, "a" + agent + " l" + land, edits) });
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
  const lands = agents * landsPerAgent;
  const batches = combiner.totals.batches - totalsBefore.batches;
  const report = {
    agents,
    lands,
    refused,
    rebased,
    elapsedMs: Math.round(elapsed),
    landsPerSecond: Math.round((lands * 1000) / elapsed),
    microsecondsPerLand: Math.round((elapsed * 1000) / lands),
    batches,
    callsPerBatch: Number((lands / batches).toFixed(1)),
    batchMax: combiner.totals.batchMax,
    storeRounds: combiner.totals.rounds - totalsBefore.rounds,
    objectsPutPerLand: Number(((bucket.puts - putsBefore) / lands).toFixed(1)),
    failedBatches: combiner.totals.failedBatches,
  };
  console.log(JSON.stringify(report));
  if (process.env.KINDS) console.log(JSON.stringify([...bucket.reads]));
  if (process.env.KINDS) console.log(JSON.stringify([...bucket.kinds].map(([kind, [count, total]]) => [kind, (count / lands).toFixed(2), Math.round(total / lands)])));
}

await main();
