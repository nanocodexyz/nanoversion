import { performance } from "node:perf_hooks";

const HASH_BYTES = 32;
const FRAMES_WANTS_MAX = 4096;
const TREE_VERSION = 1;
const DIRECTORY_TAG = 0;
const encoder = new TextEncoder();
const decoder = new TextDecoder();

interface Options {
  url: string;
  agents: number;
  lands: number;
  seedFiles: number;
  ref: string;
  checkouts: number;
  checkoutParallel: number;
  checkoutMode: string;
  headers: Record<string, string>;
  script: string;
  settleMs: number;
  refs: number;
}

function options(): Options {
  const args = process.argv.slice(2);
  const value = (name: string, fallback: string): string => {
    const index = args.indexOf("--" + name);
    return index >= 0 && index + 1 < args.length ? args[index + 1] : fallback;
  };
  const headers: Record<string, string> = {};
  args.forEach((arg, index) => {
    if (arg !== "--header" || index + 1 >= args.length) return;
    const [name, ...rest] = args[index + 1].split(":");
    headers[name.trim().toLowerCase()] = rest.join(":").trim();
  });
  if (process.env.NV_TOKEN) headers["authorization"] = "Bearer " + process.env.NV_TOKEN;
  if (process.env.CF_ACCESS_CLIENT_ID) headers["cf-access-client-id"] = process.env.CF_ACCESS_CLIENT_ID;
  if (process.env.CF_ACCESS_CLIENT_SECRET) headers["cf-access-client-secret"] = process.env.CF_ACCESS_CLIENT_SECRET;
  const url = value("url", "http://127.0.0.1:8787").replace(/\/$/, "");
  return {
    url,
    agents: Number(value("agents", "64")),
    lands: Number(value("lands", "20")),
    seedFiles: Number(value("seed-files", "1000")),
    ref: value("ref", "bench/" + Date.now().toString(36)),
    checkouts: Number(value("checkouts", "50")),
    checkoutParallel: Number(value("checkout-parallel", "16")),
    checkoutMode: value("checkout-mode", "frames"),
    headers,
    script: value("script", "nanoversion"),
    settleMs: Number(value("settle-ms", "11000")),
    refs: Number(value("refs", "1")),
  };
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
  str(value: string): void {
    const bytes = encoder.encode(value);
    this.u32(bytes.length);
    this.parts.push(bytes);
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

function writeRequest(parent: Uint8Array | null, message: string, edits: [string, string][], ref: string): Uint8Array {
  const out = new Bytes();
  if (parent === null) out.u8(0);
  else {
    out.u8(1);
    out.raw(parent);
  }
  out.str("load");
  out.str(message);
  out.u64(Date.now());
  out.u32(edits.length);
  for (const [path, content] of edits) {
    out.str(path);
    out.u8(1);
    out.str(content);
  }
  out.u8(1);
  out.str(ref);
  return out.finish();
}

function wants(namespace: number, hashes: Uint8Array[]): Uint8Array {
  const out = new Bytes();
  out.u32(hashes.length);
  for (const hash of hashes) {
    out.u8(namespace);
    out.raw(hash);
  }
  return out.finish();
}

function hex(bytes: Uint8Array): string {
  return Buffer.from(bytes).toString("hex");
}

function lines(prefix: string, count: number): string {
  return Array.from({ length: count }, (_, line) => prefix + " line " + line + "\n").join("");
}

function percentile(sorted: number[], p: number): number {
  if (sorted.length === 0) return 0;
  return Math.round(sorted[Math.min(sorted.length - 1, Math.floor((sorted.length * p) / 100))] * 10) / 10;
}

function latency(samples: number[]): Record<string, number> {
  const sorted = [...samples].sort((left, right) => left - right);
  return { p50: percentile(sorted, 50), p90: percentile(sorted, 90), p99: percentile(sorted, 99), max: percentile(sorted, 100) };
}

const cost = { durable: 0, r2Reads: 0, r2Writes: 0, requests: 0, bytesIn: 0, bytesOut: 0 };
const cacheTiers = new Map<string, number>();

const phaseSamples = new Map<string, number[]>();
const laneSamples = new Map<number, number[]>();

function recordTiming(header: string | null, lane: string | null, elapsedMs: number): void {
  for (const part of (header ?? "").split(",")) {
    const [name, ...params] = part.trim().split(";");
    const duration = params.find((param) => param.startsWith("dur="));
    if (!name || duration === undefined) continue;
    const samples = phaseSamples.get(name) ?? [];
    samples.push(Number(duration.slice("dur=".length)));
    phaseSamples.set(name, samples);
  }
  if (lane === null) return;
  const samples = laneSamples.get(Number(lane)) ?? [];
  samples.push(elapsedMs);
  laneSamples.set(Number(lane), samples);
}

function laneHistograms(before: Map<string, number>, after: Map<string, number>, lanes: number): Record<string, unknown>[] {
  const rows: Record<string, unknown>[] = [];
  for (let lane = 0; lane < lanes; lane++) {
    const delta = (name: string): number => (after.get("lane" + lane + "_" + name) ?? 0) - (before.get("lane" + lane + "_" + name) ?? 0);
    const quantiles = (phase: string): Record<string, number | string> => {
      const prefix = "land_" + phase + "_ms_le_";
      const buckets = [...after.keys()]
        .filter((name) => name.startsWith("lane" + lane + "_" + prefix))
        .map((name) => name.slice(("lane" + lane + "_" + prefix).length))
        .map((bound) => ({ bound, count: delta(prefix + bound) }))
        .sort((left, right) => (left.bound === "inf" ? Infinity : Number(left.bound)) - (right.bound === "inf" ? Infinity : Number(right.bound)));
      const total = buckets.reduce((sum, bucket) => sum + bucket.count, 0);
      const at = (p: number): number | string => {
        let seen = 0;
        for (const bucket of buckets) {
          seen += bucket.count;
          if (seen >= (total * p) / 100) return bucket.bound === "inf" ? "inf" : Number(bucket.bound);
        }
        return 0;
      };
      return { p50: at(50), p90: at(90), p99: at(99) };
    };
    const rpcs: Record<string, number> = {};
    for (const name of after.keys()) {
      const prefix = "lane" + lane + "_rpc_";
      if (name.startsWith(prefix) && delta(name.slice(("lane" + lane + "_").length)) > 0) rpcs[name.slice(prefix.length)] = delta(name.slice(("lane" + lane + "_").length));
    }
    const client = latency(laneSamples.get(lane) ?? []);
    rows.push({
      lane,
      lands: (laneSamples.get(lane) ?? []).length,
      clientMs: client,
      batches: delta("batches"),
      callsPerBatch: Number((delta("calls") / Math.max(delta("batches"), 1)).toFixed(1)),
      storeReads: delta("storeReads"),
      siblingReads: delta("siblingReads"),
      queueMsBucket: quantiles("queue"),
      durableMsBucket: quantiles("durable"),
      rpcs,
    });
  }
  return rows;
}

async function call(opts: Options, method: string, path: string, body?: Uint8Array): Promise<{ status: number; body: Uint8Array; timing: string | null; lane: string | null }> {
  const response = await fetch(opts.url + path, {
    method,
    headers: { ...opts.headers, ...(body ? { "content-type": "application/octet-stream" } : {}) },
    body: body as BodyInit | undefined,
  });
  const bytes = new Uint8Array(await response.arrayBuffer());
  cost.requests++;
  cost.bytesOut += body?.length ?? 0;
  cost.bytesIn += bytes.length;
  for (const part of (response.headers.get("x-nv-cost") ?? "").split(",")) {
    const [name, count] = part.split("=");
    if (name === "do") cost.durable += Number(count);
    if (name === "r2-reads") cost.r2Reads += Number(count);
    if (name === "r2-writes") cost.r2Writes += Number(count);
  }
  const tier = response.headers.get("x-nv-cache");
  if (tier !== null) cacheTiers.set(tier, (cacheTiers.get(tier) ?? 0) + 1);
  return { status: response.status, body: bytes, timing: response.headers.get("server-timing"), lane: response.headers.get("x-nv-lane") };
}

async function stats(opts: Options): Promise<Map<string, number>> {
  const response = await call(opts, "GET", "/v1/stats");
  const out = new Map<string, number>();
  for (const line of decoder.decode(response.body).split("\n")) {
    const [name, value] = line.split(" ");
    if (name && value !== undefined && !Number.isNaN(Number(value))) out.set(name, Number(value));
  }
  return out;
}

function landedHead(body: Uint8Array): { head: Uint8Array; rebased: boolean } {
  const head = body.slice(HASH_BYTES + 2, HASH_BYTES + 2 + HASH_BYTES);
  const previousTag = body[HASH_BYTES + 2 + HASH_BYTES];
  const rebasedAt = HASH_BYTES + 2 + HASH_BYTES + 1 + (previousTag === 1 ? HASH_BYTES : 0);
  return { head, rebased: body[rebasedAt] === 1 };
}

interface Entry {
  directory: boolean;
  name: string;
  hash: Uint8Array;
}

function decodeTree(bytes: Uint8Array): Entry[] {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  if (bytes[0] !== TREE_VERSION) throw new Error("tree version " + bytes[0]);
  const count = view.getUint32(1, true);
  const entries: Entry[] = [];
  let offset = 5;
  for (let index = 0; index < count; index++) {
    const tag = bytes[offset++];
    const length = view.getUint32(offset, true);
    const name = decoder.decode(bytes.subarray(offset + 4, offset + 4 + length));
    offset += 4 + length;
    entries.push({ directory: tag === DIRECTORY_TAG, name, hash: bytes.slice(offset, offset + HASH_BYTES) });
    offset += HASH_BYTES + 8;
  }
  return entries;
}

function decodeObjects(bytes: Uint8Array): (Uint8Array | null)[] {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const count = view.getUint32(0, true);
  const out: (Uint8Array | null)[] = [];
  let offset = 4;
  for (let index = 0; index < count; index++) {
    if (bytes[offset++] === 0) {
      out.push(null);
      continue;
    }
    const length = view.getUint32(offset, true);
    out.push(bytes.subarray(offset + 4, offset + 4 + length));
    offset += 4 + length;
  }
  return out;
}

function decodePack(bytes: Uint8Array): Map<string, Uint8Array> {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const count = view.getUint32(0, true);
  const out = new Map<string, Uint8Array>();
  let offset = 4;
  for (let index = 0; index < count; index++) {
    const tag = bytes[offset];
    const id = (tag === 3 ? "tree/" : "blob/") + hex(bytes.subarray(offset + 1, offset + 1 + HASH_BYTES));
    const length = view.getUint32(offset + 1 + HASH_BYTES, true);
    out.set(id, bytes.subarray(offset + 5 + HASH_BYTES, offset + 5 + HASH_BYTES + length));
    offset += 5 + HASH_BYTES + length;
  }
  if (offset !== bytes.length) throw new Error("pack has trailing bytes");
  return out;
}

async function checkoutPacks(opts: Options, head: Uint8Array): Promise<{ files: number; bytes: number }> {
  const first = await call(opts, "GET", "/v1/pack/changeset/" + hex(head));
  if (first.status !== 200) throw new Error("pack " + first.status);
  const held = decodePack(first.body);
  const [rootId] = held.keys();
  if (rootId === undefined || !rootId.startsWith("tree/")) throw new Error("pack does not start with the root tree");
  let level = [rootId.slice("tree/".length)];
  let files = 0;
  let bytes = 0;
  while (level.length > 0) {
    const absent = level.filter((tree) => !held.has("tree/" + tree));
    const fetched = await Promise.all(absent.map((tree) => call(opts, "GET", "/v1/pack/tree/" + tree)));
    for (const got of fetched) {
      if (got.status !== 200) throw new Error("pack " + got.status);
      for (const [id, value] of decodePack(got.body)) held.set(id, value);
    }
    const next: string[] = [];
    const blobs: string[] = [];
    for (const tree of level) {
      for (const entry of decodeTree(held.get("tree/" + tree)!)) {
        if (entry.directory) next.push(hex(entry.hash));
        else blobs.push(hex(entry.hash));
      }
    }
    const missing = blobs.filter((blob) => !held.has("blob/" + blob));
    for (const got of await Promise.all(missing.map((blob) => call(opts, "GET", "/v1/frame/blob/" + blob)))) {
      if (got.status !== 200) throw new Error("blob " + got.status);
      bytes += got.body.length;
    }
    for (const blob of blobs) bytes += held.get("blob/" + blob)?.length ?? 0;
    files += blobs.length;
    level = next;
  }
  return { files, bytes };
}

async function checkout(opts: Options, head: Uint8Array): Promise<{ files: number; bytes: number }> {
  if (opts.checkoutMode === "pack") return checkoutPacks(opts, head);
  const root = await call(opts, "GET", "/v1/root-tree/" + hex(head));
  if (root.status !== 200) throw new Error("root-tree " + root.status);
  let level: Uint8Array[] = [root.body.slice(0, HASH_BYTES)];
  const blobs: Uint8Array[] = [];
  while (level.length > 0) {
    const answered = await call(opts, "POST", "/v1/objects", wants(3, level));
    if (answered.status !== 200) throw new Error("trees " + answered.status);
    const next: Uint8Array[] = [];
    for (const tree of decodeObjects(answered.body)) {
      if (tree === null) throw new Error("tree missing");
      for (const entry of decodeTree(tree)) (entry.directory ? next : blobs).push(entry.hash);
    }
    level = next;
  }
  let bytes = 0;
  if (opts.checkoutMode === "frames") {
    for (let start = 0; start < blobs.length; start += FRAMES_WANTS_MAX) {
      const got = await call(opts, "POST", "/v1/frames", wants(1, blobs.slice(start, start + FRAMES_WANTS_MAX)));
      if (got.status !== 200) throw new Error("frames " + got.status);
      for (const frame of decodeObjects(got.body)) {
        if (frame === null) throw new Error("blob missing");
        bytes += frame.length;
      }
    }
    return { files: blobs.length, bytes };
  }
  const frames = [...blobs];
  await Promise.all(
    Array.from({ length: 8 }, async () => {
      while (frames.length > 0) {
        const blob = frames.pop()!;
        const got = await call(opts, "GET", "/v1/frame/blob/" + hex(blob));
        if (got.status !== 200) throw new Error("blob " + got.status);
        bytes += got.body.length;
      }
    }),
  );
  return { files: blobs.length, bytes };
}

async function analytics(opts: Options, startedIso: string, endedIso: string): Promise<unknown> {
  const token = process.env.CF_API_TOKEN;
  const account = process.env.CF_ACCOUNT_ID;
  if (!token || !account) return "set CF_API_TOKEN (Account Analytics: Read) and CF_ACCOUNT_ID for CPU time and billed operation counts";
  const query = `query ($account: String!, $script: String!, $start: Time!, $end: Time!) {
    viewer { accounts(filter: { accountTag: $account }) {
      workers: workersInvocationsAdaptive(limit: 100, filter: { scriptName: $script, datetime_geq: $start, datetime_leq: $end }) {
        sum { requests subrequests errors } quantiles { cpuTimeP50 cpuTimeP99 }
      }
      durable: durableObjectsInvocationsAdaptiveGroups(limit: 100, filter: { datetime_geq: $start, datetime_leq: $end }) { sum { requests } }
      durableCpu: durableObjectsPeriodicGroups(limit: 100, filter: { datetime_geq: $start, datetime_leq: $end }) { sum { cpuTime activeTime storageRowsWritten storageRowsRead } }
      r2: r2OperationsAdaptiveGroups(limit: 100, filter: { datetime_geq: $start, datetime_leq: $end }) { sum { requests } dimensions { actionType } }
    } }
  }`;
  const response = await fetch("https://api.cloudflare.com/client/v4/graphql", {
    method: "POST",
    headers: { authorization: "Bearer " + token, "content-type": "application/json" },
    body: JSON.stringify({ query, variables: { account, script: opts.script, start: startedIso, end: endedIso } }),
  });
  return response.json();
}

async function main(): Promise<void> {
  const opts = options();
  const seedEdits: [string, string][] = Array.from({ length: opts.seedFiles }, (_, file) => {
    const path = "src/d" + (file % 50) + "/f" + file + ".txt";
    return [path, lines(path, 20)];
  });
  const seeded = await call(opts, "POST", "/v1/write", writeRequest(null, "seed", seedEdits, opts.ref));
  if (seeded.status !== 200) throw new Error("seed write answered " + seeded.status + ": " + decoder.decode(seeded.body));
  const seedHead = landedHead(seeded.body).head;
  const before = await stats(opts);
  const costBefore = { ...cost };
  const startedIso = new Date().toISOString();
  const samples: number[] = [];
  const statuses = new Map<number, number>();
  let rebased = 0;
  const started = performance.now();
  await Promise.all(
    Array.from({ length: opts.agents }, async (_, agent) => {
      let base = seedHead;
      const ref = opts.refs === 1 ? opts.ref : opts.ref + "-" + (agent % opts.refs);
      for (let land = 0; land < opts.lands; land++) {
        const file = "src/d" + (agent % 50) + "/f" + (agent % opts.seedFiles) + ".txt";
        const edits: [string, string][] = [
          [file, lines(file, 20).replace(" line 3\n", " line 3 by agent " + agent + " land " + land + "\n")],
          ["agents/a" + agent + "/l" + (land % 8) + ".txt", "agent " + agent + " land " + land + "\n"],
        ];
        const sent = performance.now();
        const answer = await call(opts, "POST", "/v1/write", writeRequest(base, "a" + agent + " l" + land, edits, ref));
        samples.push(performance.now() - sent);
        recordTiming(answer.timing, answer.lane, performance.now() - sent);
        statuses.set(answer.status, (statuses.get(answer.status) ?? 0) + 1);
        if (answer.status !== 200) continue;
        const landed = landedHead(answer.body);
        if (landed.rebased) rebased++;
        base = landed.head;
      }
    }),
  );
  const elapsed = performance.now() - started;
  if (opts.settleMs > 0) await new Promise((resolve) => setTimeout(resolve, opts.settleMs));
  const after = await stats(opts);
  const landCost = { durable: cost.durable - costBefore.durable, r2Reads: cost.r2Reads - costBefore.r2Reads, r2Writes: cost.r2Writes - costBefore.r2Writes };
  const delta = (name: string): number => (after.get(name) ?? 0) - (before.get(name) ?? 0);
  const lands = opts.agents * opts.lands;
  const ok = statuses.get(200) ?? 0;
  const head = await call(opts, "GET", "/v1/ref/" + opts.ref);
  const headHash = head.body.slice(1, 1 + HASH_BYTES);
  cacheTiers.clear();
  const checkoutSamples: number[] = [];
  let checkoutFiles = 0;
  let checkoutBytes = 0;
  const checkoutStarted = performance.now();
  let remaining = opts.checkouts;
  await Promise.all(
    Array.from({ length: Math.min(opts.checkoutParallel, opts.checkouts) }, async () => {
      while (remaining > 0) {
        remaining--;
        const sent = performance.now();
        const done = await checkout(opts, headHash);
        checkoutSamples.push(performance.now() - sent);
        checkoutFiles += done.files;
        checkoutBytes += done.bytes;
      }
    }),
  );
  const checkoutElapsed = performance.now() - checkoutStarted;
  const endedIso = new Date().toISOString();
  const tiers = Object.fromEntries(cacheTiers);
  const served = [...cacheTiers.values()].reduce((total, count) => total + count, 0);
  const packs = delta("repo_packs");
  const sqliteRows = delta("repo_sqliteRows");
  const perMillion = (count: number, price: number): number => Math.round(((count / Math.max(ok, 1)) * price) * 100) / 100;
  const report = {
    url: opts.url,
    ref: opts.ref,
    agents: opts.agents,
    refs: opts.refs,
    lands,
    landed: ok,
    statuses: Object.fromEntries(statuses),
    rebased,
    landsPerSecond: Math.round((ok * 1000) / elapsed),
    writeLatencyMs: latency(samples),
    writePhasesMs: Object.fromEntries([...phaseSamples].sort(([left], [right]) => (left < right ? -1 : 1)).map(([name, values]) => [name, latency(values)])),
    lanes: laneHistograms(before, after, after.get("repo_lanes") ?? 1),
    durableObject: {
      batches: delta("repo_batches"),
      callsPerBatch: Number((delta("repo_calls") / Math.max(delta("repo_batches"), 1)).toFixed(1)),
      packs,
      packObjectsPerLand: Number((delta("repo_packObjects") / Math.max(ok, 1)).toFixed(1)),
      packBytesPerLand: Math.round(delta("repo_putBytes") / Math.max(ok, 1)),
      putMsPerPack: Math.round(delta("repo_putMs") / Math.max(packs, 1)),
      commitWaitMsPerBatch: Math.round(delta("repo_commitWaitMs") / Math.max(delta("repo_batches"), 1)),
      storeReadsPerLand: Number((delta("repo_storeReads") / Math.max(ok, 1)).toFixed(2)),
      failedBatches: delta("repo_failedBatches"),
      note: "stats are per Durable Object (exact) plus the one isolate that answered /v1/stats (partial)",
    },
    costCountsPerLand: {
      workerRequests: 1,
      durableObjectRequests: Number((landCost.durable / Math.max(ok, 1)).toFixed(2)),
      r2ClassA: Number(((landCost.r2Writes + delta("repo_flushes") + delta("repo_directPacks") + delta("repo_mirrorPuts")) / Math.max(ok, 1)).toFixed(3)),
      r2ClassB: Number(((landCost.r2Reads + delta("repo_storeReads") + delta("repo_packReads")) / Math.max(ok, 1)).toFixed(3)),
      sqliteRowsWritten: Number((sqliteRows / Math.max(ok, 1)).toFixed(2)),
    },
    estimatedUsdPerMillionLands: {
      workers: 0.3,
      durableObjectRequests: perMillion(landCost.durable, 0.15),
      r2ClassA: perMillion(landCost.r2Writes + delta("repo_flushes") + delta("repo_directPacks") + delta("repo_mirrorPuts"), 4.5),
      r2ClassB: perMillion(landCost.r2Reads + delta("repo_storeReads") + delta("repo_packReads"), 0.36),
      sqliteRows: perMillion(sqliteRows, 1.0),
      note: "list prices; excludes Worker and Durable Object duration/CPU (see analytics)",
    },
    checkout: {
      checkouts: opts.checkouts,
      parallel: opts.checkoutParallel,
      mode: opts.checkoutMode,
      filesEach: Math.round(checkoutFiles / Math.max(opts.checkouts, 1)),
      checkoutsPerSecond: Number(((opts.checkouts * 1000) / checkoutElapsed).toFixed(2)),
      filesPerSecond: Math.round((checkoutFiles * 1000) / checkoutElapsed),
      megabytesPerSecond: Number((checkoutBytes / 1e6 / (checkoutElapsed / 1000)).toFixed(2)),
      latencyMs: latency(checkoutSamples),
      cacheTiers: tiers,
      edgeCacheHitRate: Number(((cacheTiers.get("edge") ?? 0) / Math.max(served, 1)).toFixed(4)),
      anyCacheHitRate: Number((((cacheTiers.get("edge") ?? 0) + (cacheTiers.get("isolate") ?? 0)) / Math.max(served, 1)).toFixed(4)),
    },
    totals: { requests: cost.requests, bytesSent: cost.bytesOut, bytesReceived: cost.bytesIn },
    analytics: await analytics(opts, startedIso, endedIso),
  };
  console.log(JSON.stringify(report, null, 2));
}

await main();
