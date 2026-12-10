import { DurableObject } from "cloudflare:workers";
import { encodeAuthorize } from "./auth";
import { type Answer, type WsAnswer, WRITES_BATCH_MAX, WS_FRAMES_TAG, WS_FRAME_HEADER_BYTES, WS_WRITE_FRAME_BYTES_MAX, concat, decodeWsWriteFrames, encodeWsWriteFrames, encodeWsWriteResponse, toHex } from "./codec";
import { Combiner, type Queued, type RepoStorage, type Seed, type Sink } from "./combiner";
import { ObjectCache, type Pending } from "./objects";
import { type PackEntry, RECORD_HEADER_BYTES, RECORD_TRAILER_BYTES, encodePack, indexPack } from "./pack";
import { type EncodedIndex, INDEX_CACHED_PACKS_MAX, INDEX_ENTRY_BYTES, PackIndex, encodeIndex, findIn } from "./packindex";
import { type Scope, laneName, laneOf, scopeOf } from "./lanes";
import { DICTIONARY_REF } from "./refs";
import { type Env, engines, route, scratchEngines } from "./serve";
import { type Bucket } from "./steps";
import { type LandTiming } from "./timing";
import { type LiveItem } from "./ui/live";
import { LIVE_PATH, RepoLive, addStats, emptyStats } from "./ui/live";
import { writeLandRef } from "./ui/wire";

export const LEGACY_REF_PREFIX = "ref/";
export const WARM_ROW_BYTES_MAX = 1024 * 1024;
export const WARM_OBJECT_BYTES_MAX = 1024;
export const LOG_SLOTS = 2048;
export const LOG_ROW_BYTES_MAX = 1536 * 1024;
export const LOG_BYTES_MAX = 64 * 1024 * 1024;
export const LOG_RAM_BYTES_MAX = 4 * 1024 * 1024;
export const FLUSH_BYTES_MIN = 2 * 1024 * 1024;
export const FLUSH_BYTES_MAX = 8 * 1024 * 1024;
export const FLUSH_INTERVAL_MS = 10_000;
export const FLUSH_RETRY_MS = 1000;
export const TRAIN_IDLE_DELAY_MS = 5_000;
export const PACK_READ_GAP_BYTES_MAX = 256 * 1024;
export const CHANGESET_NEIGHBORS_MAX = 4096;
const LOG_CHANGESET_NEIGHBORS_MAX = 512;
const LOG_CHANGESET_NEIGHBORS_BYTES_MAX = 512 * 1024;
const CHANGESET_PREFIX = "changeset/";
const INDEX_TAG_CHANGESET = 2;
export const DICTIONARY_RECHECK_MS = 30_000;
export const SAMPLES_FORWARD_MS = 1000;
export const SAMPLES_FORWARD_MAX = 4096;
export const RELAY_INTERVAL_MS = 200;
export const RELAY_LANDS_MAX = 60;
export const SIBLING_RETRY_MAX = 3;
export const SIBLING_RETRY_BASE_MS = 15;
export const FANOUT_CONCURRENCY = 16;
export const R2_RETRY_MAX = 3;
export const R2_RETRY_BASE_MS = 15;
export const WS_WRITE_PATH = "/v1/ws";
export const WS_WRITE_TAG = "write";
export const WS_LANES_HEADER = "x-nv-ws-lanes";
export const WS_LANE_HEADER = "x-nv-ws-lane";
export const WS_HINT_HEADER = "x-nv-ws-hint";
export const WS_INFLIGHT_MAX = 8192;
export const WS_INFLIGHT_BYTES_MAX = 16 * 1024 * 1024;
export const WS_SEND_BYTES_MAX = 1024 * 1024 - 64 * 1024;
export const SEED_KEY_SUFFIX = "/seed-bundle";
export const SEED_INLINE_BYTES_MAX = 8 * 1024 * 1024;
export const SEED_CACHE_BYTES_MAX = 32 * 1024 * 1024;
export const REPO_CACHE_BYTES_CAP = 24 * 1024 * 1024;
export const SEED_RECHECK_MS = 1000;

const RECORD_OVERHEAD_BYTES = RECORD_HEADER_BYTES + RECORD_TRAILER_BYTES;

interface SeedManifest {
  key: string;
  index: EncodedIndex;
  pack: Uint8Array | null;
}

interface PackSlice {
  id: string;
  offset: number;
  length: number;
}

const seedManifests = new Map<string, SeedManifest>();
const seedLoads = new Map<string, Promise<SeedManifest | null>>();
let seedCacheBytes = 0;
let repoCache: ObjectCache | null = null;
let isolateLogRamBytes = 0;
let isolateLogRamBytesMax = 0;

function trackLogRam(delta: number): void {
  isolateLogRamBytes += delta;
  isolateLogRamBytesMax = Math.max(isolateLogRamBytesMax, isolateLogRamBytes);
}

function isolateRepoCache(bytesMax: number): ObjectCache {
  repoCache ??= new ObjectCache(Math.min(bytesMax, REPO_CACHE_BYTES_CAP));
  return repoCache;
}

function seedBytes(manifest: SeedManifest): number {
  return manifest.index.fingerprints.length + manifest.index.entries.length + (manifest.pack?.length ?? 0);
}

function forgetSeed(repo: string): void {
  const known = seedManifests.get(repo);
  if (known === undefined) return;
  seedManifests.delete(repo);
  seedCacheBytes -= seedBytes(known);
}

function keepSeed(repo: string, manifest: SeedManifest): void {
  forgetSeed(repo);
  const bytes = seedBytes(manifest);
  if (bytes > SEED_CACHE_BYTES_MAX) return;
  for (const oldest of seedManifests.keys()) {
    if (seedCacheBytes + bytes <= SEED_CACHE_BYTES_MAX) break;
    forgetSeed(oldest);
  }
  seedManifests.set(repo, manifest);
  seedCacheBytes += bytes;
}

function encodeSeed(manifest: SeedManifest): Uint8Array {
  const key = encoder.encode(manifest.key);
  const fingerprints = manifest.index.fingerprints;
  const entries = manifest.index.entries;
  const pack = manifest.pack ?? new Uint8Array(0);
  const out = new Uint8Array(12 + key.length + fingerprints.length + entries.length + pack.length);
  const view = new DataView(out.buffer);
  view.setUint32(0, key.length, true);
  out.set(key, 4);
  view.setUint32(4 + key.length, fingerprints.length, true);
  view.setUint32(8 + key.length, entries.length, true);
  out.set(fingerprints, 12 + key.length);
  out.set(entries, 12 + key.length + fingerprints.length);
  out.set(pack, 12 + key.length + fingerprints.length + entries.length);
  return out;
}

function decodeSeed(bytes: Uint8Array): SeedManifest {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const keyLength = view.getUint32(0, true);
  const key = decoder.decode(bytes.subarray(4, 4 + keyLength));
  const fingerprintsLength = view.getUint32(4 + keyLength, true);
  const entriesLength = view.getUint32(8 + keyLength, true);
  const fingerprintsStart = 12 + keyLength;
  const entriesStart = fingerprintsStart + fingerprintsLength;
  const packStart = entriesStart + entriesLength;
  if (packStart > bytes.length) throw new Error("seed bundle truncated");
  return {
    key,
    index: {
      fingerprints: bytes.slice(fingerprintsStart, entriesStart),
      entries: bytes.slice(entriesStart, packStart),
    },
    pack: packStart < bytes.length ? bytes.slice(packStart) : null,
  };
}

function isSeedWrite(body: Uint8Array): boolean {
  return body.length > 0 && body[0] === 0;
}

interface WsWriteMeta {
  repo: string;
  lanes: number;
  lane: number;
  hint?: number;
  auth: string;
  busy?: boolean;
}

interface LogBatch {
  slot: number;
  seq: number;
  byteLength: number;
  bytes: Uint8Array | null;
  entries: PackEntry[];
  refs: [string, Uint8Array][];
}

interface SpilledEntry {
  seq: number;
  slot: number;
  offset: number;
  length: number;
}

export interface Landed {
  answer: Answer;
  dictionary: Uint8Array | null;
  objects: Seed[];
  timing: LandTiming | null;
}

export interface Written {
  answer: Answer;
  dictionary: Uint8Array | null;
  train: string[] | null;
  timing: LandTiming | null;
}

export interface WrittenBatch {
  answers: Answer[];
  dictionary: Uint8Array | null;
  train: string[] | null;
  timings: (LandTiming | null)[];
}

const LANDED_CHANGESET_OFFSET = 1;
const HASH_BYTES = 32;

const encoder = new TextEncoder();
const decoder = new TextDecoder();

function buffer(bytes: Uint8Array): ArrayBuffer {
  return bytes.byteOffset === 0 && bytes.byteLength === bytes.buffer.byteLength
    ? (bytes.buffer as ArrayBuffer)
    : (bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) as ArrayBuffer);
}

function own(bytes: Uint8Array): Uint8Array {
  return bytes.byteOffset === 0 && bytes.byteLength === bytes.buffer.byteLength ? bytes : bytes.slice();
}

function encodeWarm(objects: Pending[]): Uint8Array {
  const parts: Uint8Array[] = [];
  let bytes = 0;
  for (const object of objects) {
    const id = encoder.encode(object.id);
    if (bytes + 8 + id.length + object.bytes.length > WARM_ROW_BYTES_MAX) break;
    const header = new Uint8Array(8);
    const view = new DataView(header.buffer);
    view.setUint32(0, id.length, true);
    view.setUint32(4, object.bytes.length, true);
    parts.push(header, id, object.bytes);
    bytes += 8 + id.length + object.bytes.length;
  }
  return concat(parts);
}

function decodeWarm(bytes: Uint8Array): Pending[] {
  const objects: Pending[] = [];
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  let offset = 0;
  while (offset + 8 <= bytes.length) {
    const idBytes = view.getUint32(offset, true);
    const length = view.getUint32(offset + 4, true);
    if (offset + 8 + idBytes + length > bytes.length) break;
    const id = decoder.decode(bytes.subarray(offset + 8, offset + 8 + idBytes));
    objects.push({ id, bytes: bytes.slice(offset + 8 + idBytes, offset + 8 + idBytes + length) });
    offset += 8 + idBytes + length;
  }
  return objects;
}

export function encodeRefList(refs: [string, Uint8Array][]): Uint8Array {
  const parts: Uint8Array[] = [];
  for (const [name, hash] of refs) {
    if (hash.length !== HASH_BYTES) throw new Error("ref hash is 32 bytes");
    const bytes = encoder.encode(name);
    const header = new Uint8Array(4);
    new DataView(header.buffer).setUint32(0, bytes.length, true);
    parts.push(header, bytes, hash);
  }
  return concat(parts);
}

export function decodeRefList(bytes: Uint8Array): [string, Uint8Array][] {
  const refs: [string, Uint8Array][] = [];
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  let offset = 0;
  while (offset < bytes.length) {
    if (offset + 4 > bytes.length) throw new Error("log refs truncated");
    const length = view.getUint32(offset, true);
    if (offset + 4 + length + HASH_BYTES > bytes.length) throw new Error("log refs truncated");
    refs.push([decoder.decode(bytes.subarray(offset + 4, offset + 4 + length)), bytes.slice(offset + 4 + length, offset + 4 + length + HASH_BYTES)]);
    offset += 4 + length + HASH_BYTES;
  }
  return refs;
}

function partitionForLog(objects: Pending[]): { chunks: Pending[][]; direct: Pending[] } {
  const chunks: Pending[][] = [];
  const direct: Pending[] = [];
  let current: Pending[] = [];
  let currentBytes = 0;
  for (const object of objects) {
    const recordBytes = RECORD_OVERHEAD_BYTES + object.bytes.length;
    if (recordBytes > LOG_ROW_BYTES_MAX) {
      direct.push(object);
      continue;
    }
    if (current.length > 0 && currentBytes + recordBytes > LOG_ROW_BYTES_MAX) {
      chunks.push(current);
      current = [];
      currentBytes = 0;
    }
    current.push(object);
    currentBytes += recordBytes;
  }
  if (current.length > 0) chunks.push(current);
  return { chunks, direct };
}

async function withRetry<T>(attempts: number, baseMs: number, work: () => Promise<T>): Promise<T> {
  let last: unknown;
  for (let attempt = 0; attempt < attempts; attempt++) {
    try {
      return await work();
    } catch (error) {
      last = error;
      if (attempt + 1 < attempts) {
        const delayMs = baseMs * (1 << attempt) + Math.floor(Math.random() * baseMs);
        await new Promise((resolve) => setTimeout(resolve, delayMs));
      }
    }
  }
  throw last;
}

function retryingBucket(bucket: R2Bucket): Bucket {
  return {
    get: (key) => withRetry(R2_RETRY_MAX, R2_RETRY_BASE_MS, () => bucket.get(key)),
    put: (key, bytes) => withRetry(R2_RETRY_MAX, R2_RETRY_BASE_MS, () => bucket.put(key, bytes)),
  };
}

export class RepoObject extends DurableObject<Env> {
  private refs = new Map<string, Uint8Array>();
  private combiner: Combiner | null = null;
  private live: RepoLive | null = null;
  private warmed: Pending[] = [];
  private repo = "";
  private log = new Map<number, LogBatch>();
  private usedSlots = new Set<number>();
  private logObjects = new Map<string, Uint8Array>();
  private logSpilled = new Map<string, SpilledEntry>();
  private logBytes = 0;
  private logRamBytes = 0;
  private nextSeq = 0;
  private writes: Promise<void> = Promise.resolve();
  private brokenGeneration = -1;
  private flushing: Promise<void> | null = null;
  private flushAll = false;
  private flushWaiters: (() => void)[] = [];
  private alarmSet = false;
  private lastSiblingLane: number | null = null;
  private index: PackIndex | null = null;
  private packIndexes = new Map<number, { key: string; index: EncodedIndex }>();
  private legacyIndex = false;
  private scope: Scope | null = null;
  private laneCount = 0;
  private dictionaryCheckedMs = 0;
  private trainOffer: string[] | null = null;
  private samplesOut: [string, number][] = [];
  private samplesForwarding = false;
  private samplesUnwanted = false;
  private relayOut: LiveItem | null = null;
  private relayTimer: ReturnType<typeof setTimeout> | null = null;
  private lastRelayMs = 0;
  private seedWanted = false;
  private wsMetas = new WeakMap<WebSocket, WsWriteMeta>();
  private wsSinks = new WeakMap<WebSocket, Sink>();
  private wsOut = new Map<WebSocket, WsAnswer[]>();
  private wsBusy = new Map<WebSocket, number>();
  private wsFlushing = false;
  private wsInflight = 0;
  private wsInflightBytes = 0;
  private seedCheckedMs = -SEED_RECHECK_MS;
  readonly rpcs = { write: 0, writeBatch: 0, wsWrite: 0, land: 0, call: 0, objects: 0, sample: 0, relay: 0, lanes: 0, dictionary: 0, dictionaryOrTrain: 0, adopt: 0, learn: 0 };
  readonly counts = { rpc: 0, mirrorPuts: 0, warmRows: 0, warmLoaded: 0, lookasides: 0, indexHits: 0, packReads: 0, packReadMs: 0, sqliteRows: 0, walRows: 0, walHits: 0, walBytesMax: 0, flushes: 0, flushMs: 0, flushFailures: 0, directPacks: 0, indexLoads: 0, oldPackScans: 0, siblingReads: 0, seedPublishes: 0, seedLoads: 0, seedReads: 0, seedHits: 0, wsSendFailures: 0, wsBadFrames: 0, changesetNeighbors: 0 };

  constructor(state: DurableObjectState, env: Env) {
    super(state, env);
    for (const socket of state.getWebSockets(WS_WRITE_TAG)) {
      const meta = socket.deserializeAttachment() as WsWriteMeta | null;
      if (meta?.busy !== true) continue;
      try {
        socket.close(1012, "restarted with writes in flight");
      } catch {}
    }
    void state.blockConcurrencyWhile(async () => {
      const sql = state.storage.sql;
      const tables = new Set(sql.exec<{ name: string }>("SELECT name FROM sqlite_master WHERE type = 'table'").toArray().map((row) => row.name));
      sql.exec("CREATE TABLE IF NOT EXISTS refs (name TEXT PRIMARY KEY, hash BLOB NOT NULL)");
      sql.exec("CREATE TABLE IF NOT EXISTS warm (seq INTEGER PRIMARY KEY, objects BLOB NOT NULL)");
      sql.exec("CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)");
      sql.exec("CREATE TABLE IF NOT EXISTS log (slot INTEGER PRIMARY KEY, seq INTEGER NOT NULL, pack BLOB NOT NULL, refs BLOB NOT NULL)");
      sql.exec("CREATE TABLE IF NOT EXISTS packindex (seq INTEGER PRIMARY KEY, key TEXT NOT NULL, fingerprints BLOB NOT NULL, entries BLOB NOT NULL)");
      const meta = new Map(sql.exec<{ key: string; value: string }>("SELECT key, value FROM meta").toArray().map((row) => [row.key, row.value]));
      this.repo = meta.get("repo") ?? "";
      this.laneCount = Number(meta.get("lanes") ?? 0);
      const flushed = Number(meta.get("flushed") ?? -1);
      for (const row of sql.exec<{ name: string; hash: ArrayBuffer }>("SELECT name, hash FROM refs")) this.refs.set(row.name, new Uint8Array(row.hash));
      if (this.refs.size === 0) {
        const legacy = await state.storage.list<Uint8Array>({ prefix: LEGACY_REF_PREFIX });
        for (const [key, hash] of legacy) {
          const name = key.slice(LEGACY_REF_PREFIX.length);
          this.refs.set(name, new Uint8Array(hash));
          sql.exec("INSERT INTO refs (name, hash) VALUES (?, ?)", name, buffer(new Uint8Array(hash)));
        }
      }
      this.nextSeq = flushed + 1;
      for (const row of sql.exec<{ slot: number; seq: number; pack: ArrayBuffer; refs: ArrayBuffer }>("SELECT slot, seq, pack, refs FROM log WHERE seq > ? ORDER BY seq", flushed).toArray()) {
        const refs = decodeRefList(new Uint8Array(row.refs));
        const bytes = new Uint8Array(row.pack);
        this.remember({ slot: row.slot, seq: row.seq, byteLength: bytes.length, bytes, entries: indexPack(bytes), refs });
        for (const [name, hash] of refs) this.refs.set(name, hash);
        this.nextSeq = Math.max(this.nextSeq, row.seq + 1);
      }
      if (tables.has("wal")) {
        for (const row of sql.exec<{ pack: ArrayBuffer }>("SELECT pack FROM wal ORDER BY seq").toArray()) {
          const bytes = new Uint8Array(row.pack);
          this.append(bytes, indexPack(bytes), []);
        }
        sql.exec("DROP TABLE wal");
      }
      this.legacyIndex = tables.has("objects") && tables.has("packs");
      if (this.log.size > 0) {
        this.alarmSet = true;
        await state.storage.setAlarm(Date.now() + 1);
      }
      for (const row of sql.exec<{ objects: ArrayBuffer }>("SELECT objects FROM warm ORDER BY seq")) this.warmed.push(...decodeWarm(new Uint8Array(row.objects)));
      sql.exec("DELETE FROM warm WHERE seq > 0");
      this.counts.warmLoaded = this.warmed.length;
    });
  }

  private stub(lane: number): DurableObjectStub<RepoObject> {
    const scope = this.scope!;
    return this.env.REPOS.get(this.env.REPOS.idFromName(laneName(scope.repo, lane))) as DurableObjectStub<RepoObject>;
  }

  private open(scope: Scope): Combiner {
    this.scope = scope;
    if (this.lastSiblingLane === null && scope.hint !== undefined && scope.hint !== scope.lane && scope.hint >= 0 && scope.hint < scope.lanes) {
      this.lastSiblingLane = scope.hint;
    }
    if (this.combiner !== null) return this.combiner;
    const repo = scope.repo;
    if (this.repo !== repo) {
      this.ctx.storage.sql.exec("INSERT INTO meta (key, value) VALUES ('repo', ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value", repo);
      this.counts.sqliteRows++;
    }
    this.repo = repo;
    if (scope.lanes > 1 && scope.hint !== scope.lane) void this.seedManifest();
    const cache = isolateRepoCache(Number(this.env.REPO_CACHE_BYTES_MAX)).shared(repo + "\n");
    for (const object of this.warmed) cache.set(object.id, object.bytes);
    this.warmed = [];
    const combiner = new Combiner(engines, retryingBucket(this.env.OBJECTS), this.storage(), this.refs, cache, repo);
    this.combiner = combiner;
    const relay = scope.lane === 0 ? null : (item: LiveItem) => this.relaySoon(item);
    const liveState = new Proxy(this.ctx, {
      get: (target, prop) => {
        if (prop === "getWebSockets") {
          return (tag?: string) => target.getWebSockets(tag).filter((ws) => !target.getTags(ws).includes(WS_WRITE_TAG));
        }
        const value = Reflect.get(target, prop, target);
        return typeof value === "function" ? value.bind(target) : value;
      },
    });
    this.live = new RepoLive(liveState, repo, this.refs, this.env.HUB, (call) => combiner.read(call), relay);
    combiner.onPublish = (changes, batch, answers, objects) => {
      this.live?.published(changes, batch, answers);
      const dictionary = changes.get(DICTIONARY_REF);
      if (scope.lane === 0 && dictionary !== undefined) {
        const derived = objects.filter((object) => object.id.startsWith("derived-")).map((object) => ({ id: object.id, bytes: own(object.bytes) }));
        this.teachLanes(dictionary, derived);
      }
    };
    if (scope.lane !== 0) combiner.onSamples = (samples) => this.forwardSamples(samples);
    else
      combiner.trainer = (ids) => {
        this.trainOffer = ids;
        if (!this.alarmSet) {
          this.alarmSet = true;
          void this.ctx.storage.setAlarm(Date.now() + FLUSH_INTERVAL_MS);
        }
      };
    return combiner;
  }

  private storage(): RepoStorage {
    return {
      writeBatch: (objects, refs, generation) => this.writeBatch(objects, refs, generation),
      readIndexed: (ids) => this.readEverywhere(ids),
      mirror: () => {},
      stored: (id) => this.stored(id),
    };
  }

  private forwardSamples(samples: [string, number][]): void {
    if (this.samplesUnwanted) return;
    for (const sample of samples) {
      if (this.samplesOut.length >= SAMPLES_FORWARD_MAX) break;
      this.samplesOut.push(sample);
    }
    if (this.samplesForwarding) return;
    this.samplesForwarding = true;
    void (async () => {
      try {
        while (this.samplesOut.length > 0 && !this.samplesUnwanted) {
          await new Promise((resolve) => setTimeout(resolve, SAMPLES_FORWARD_MS));
          const scope = this.scope!;
          const taken = this.samplesOut.splice(0);
          const reply = await this.stub(0).sample(scopeOf(scope.repo, scope.lanes, 0), taken);
          if (!reply.want) this.samplesUnwanted = true;
        }
      } catch {
        this.samplesOut = [];
      } finally {
        this.samplesForwarding = false;
      }
    })();
  }

  private relaySoon(item: LiveItem): void {
    const held = this.relayOut;
    if (held === null) {
      const stats = emptyStats();
      addStats(stats, item.stats ?? { ...emptyStats(), lands: item.lands.length + item.more });
      this.relayOut = { ...item, heads: { ...item.heads }, lands: [...item.lands], stats };
    } else {
      addStats(held.stats!, item.stats ?? { ...emptyStats(), lands: item.lands.length + item.more });
      Object.assign(held.heads, item.heads);
      held.lands.push(...item.lands);
      held.more += item.more;
      const dropped = held.lands.length - RELAY_LANDS_MAX;
      if (dropped > 0) {
        held.lands.splice(0, dropped);
        held.more += dropped;
      }
    }
    if (this.relayTimer !== null) return;
    const delay = Math.max(0, this.lastRelayMs + RELAY_INTERVAL_MS - Date.now());
    this.relayTimer = setTimeout(() => {
      this.relayTimer = null;
      this.lastRelayMs = Date.now();
      const taken = this.relayOut;
      this.relayOut = null;
      const scope = this.scope;
      if (taken === null || scope === null) return;
      void this.stub(0)
        .relay(scopeOf(scope.repo, scope.lanes, 0), taken)
        .catch(() => {});
    }, delay);
  }

  private teachLanes(dictionary: Uint8Array, objects: Seed[]): void {
    const scope = this.scope!;
    for (let lane = 1; lane < scope.lanes; lane++) {
      void this.stub(lane)
        .learn(scopeOf(scope.repo, scope.lanes, lane), dictionary, objects)
        .catch(() => {});
    }
  }

  async learn(scope: Scope, dictionary: Uint8Array, objects: Seed[] = []): Promise<void> {
    this.counts.rpc++;
    this.rpcs.learn++;
    this.open(scope).adopt(dictionary, objects);
    this.samplesUnwanted = true;
    this.samplesOut = [];
  }

  async lanes(repo: string, configured: number): Promise<number> {
    this.counts.rpc++;
    this.rpcs.lanes++;
    if (this.laneCount > 0) return this.laneCount;
    const fresh = this.refs.size === 0 && this.log.size === 0 && !this.legacyIndex && this.ctx.storage.sql.exec("SELECT seq FROM packindex LIMIT 1").toArray().length === 0;
    this.laneCount = fresh ? configured : 1;
    this.ctx.storage.sql.exec("INSERT INTO meta (key, value) VALUES ('lanes', ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value", String(this.laneCount));
    this.counts.sqliteRows++;
    this.open(scopeOf(repo, this.laneCount, 0));
    return this.laneCount;
  }

  async sample(scope: Scope, samples: [string, number][]): Promise<{ want: boolean; train: string[] | null }> {
    this.counts.rpc++;
    this.rpcs.sample++;
    const combiner = this.open(scope);
    combiner.sample(samples);
    return { want: combiner.wantsSamples(), train: null };
  }

  async relay(scope: Scope, item: LiveItem): Promise<void> {
    this.counts.rpc++;
    this.rpcs.relay++;
    this.open(scope);
    await this.live?.relayed(item);
  }

  private async adoptDictionary(combiner: Combiner, scope: Scope): Promise<void> {
    if (scope.lane === 0 || combiner.dictionary() !== null || Date.now() - this.dictionaryCheckedMs < DICTIONARY_RECHECK_MS) return;
    this.dictionaryCheckedMs = Date.now();
    const hash = await this.stub(0).dictionary(scopeOf(scope.repo, scope.lanes, 0));
    if (hash !== null) {
      combiner.adopt(hash);
      this.samplesUnwanted = true;
    }
  }

  async write(scope: Scope, body: Uint8Array): Promise<Written> {
    this.counts.rpc++;
    this.rpcs.write++;
    const combiner = this.open(scope);
    if (isSeedWrite(body)) this.seedWanted = true;
    void this.adoptDictionary(combiner, scope).catch(() => {});
    const { answer, timing } = await combiner.submitTimed({ method: "POST", target: "/v1/write", body });
    return { answer, dictionary: combiner.dictionary(), train: null, timing };
  }

  async writeBatchRpc(scope: Scope, bodies: Uint8Array[]): Promise<WrittenBatch> {
    this.counts.rpc++;
    this.rpcs.writeBatch++;
    const combiner = this.open(scope);
    if (bodies.some(isSeedWrite)) this.seedWanted = true;
    void this.adoptDictionary(combiner, scope).catch(() => {});
    const results = await combiner.submitBatch("POST", "/v1/write", bodies);
    return {
      answers: results.map((result) => result.answer),
      dictionary: combiner.dictionary(),
      train: null,
      timings: results.map((result) => result.timing),
    };
  }

  async land(scope: Scope, target: string, seeds: Seed[], samples: [string, number][]): Promise<Landed> {
    this.counts.rpc++;
    this.rpcs.land++;
    const combiner = this.open(scope);
    void this.adoptDictionary(combiner, scope).catch(() => {});
    combiner.sample(samples);
    const { answer, timing } = await combiner.submitTimed({ method: "POST", target, body: new Uint8Array(0) }, seeds);
    const objects: Seed[] = [];
    if (answer.status === 200 && answer.body.length >= LANDED_CHANGESET_OFFSET + HASH_BYTES) {
      const id = "changeset/" + toHex(answer.body.subarray(LANDED_CHANGESET_OFFSET, LANDED_CHANGESET_OFFSET + HASH_BYTES));
      const bytes = combiner.object(id);
      if (bytes !== undefined) objects.push({ id, bytes: own(bytes) });
    }
    return { answer, dictionary: combiner.dictionary(), objects, timing };
  }

  async call(scope: Scope, method: string, target: string, body: Uint8Array): Promise<Answer> {
    this.counts.rpc++;
    this.rpcs.call++;
    const combiner = this.open(scope);
    if (method !== "GET") void this.adoptDictionary(combiner, scope).catch(() => {});
    const call = { method, target, body };
    return method === "GET" ? combiner.read(call) : combiner.submit(call);
  }

  private remember(batch: LogBatch): void {
    this.log.set(batch.seq, batch);
    this.usedSlots.add(batch.slot);
    this.logBytes += batch.byteLength;
    this.counts.walBytesMax = Math.max(this.counts.walBytesMax, this.logBytes);
    if (batch.bytes !== null) {
      this.logRamBytes += batch.bytes.length;
      trackLogRam(batch.bytes.length);
      for (const entry of batch.entries) {
        if (this.logObjects.has(entry.id) || this.logSpilled.has(entry.id)) continue;
        this.logObjects.set(entry.id, batch.bytes.subarray(entry.offset, entry.offset + entry.length));
      }
    } else {
      for (const entry of batch.entries) {
        if (this.logObjects.has(entry.id) || this.logSpilled.has(entry.id)) continue;
        this.logSpilled.set(entry.id, { seq: batch.seq, slot: batch.slot, offset: entry.offset, length: entry.length });
      }
    }
    this.spillLogRam();
  }

  private spillLogRam(): void {
    if (this.logRamBytes <= LOG_RAM_BYTES_MAX) return;
    for (const batch of this.log.values()) {
      if (this.logRamBytes <= LOG_RAM_BYTES_MAX) break;
      if (batch.bytes === null) continue;
      const held = batch.bytes;
      batch.bytes = null;
      this.logRamBytes -= held.length;
      trackLogRam(-held.length);
      for (const entry of batch.entries) {
        const current = this.logObjects.get(entry.id);
        if (current !== undefined && current.buffer === held.buffer) {
          this.logObjects.delete(entry.id);
          this.logSpilled.set(entry.id, { seq: batch.seq, slot: batch.slot, offset: entry.offset, length: entry.length });
        }
      }
    }
  }

  private append(bytes: Uint8Array, entries: PackEntry[], refs: [string, Uint8Array][]): void {
    if (this.log.size >= LOG_SLOTS) throw new Error("the log holds at most LOG_SLOTS unflushed batches");
    const seq = this.nextSeq++;
    let slot = seq % LOG_SLOTS;
    while (this.usedSlots.has(slot)) slot = (slot + 1) % LOG_SLOTS;
    this.ctx.storage.sql.exec(
      "INSERT INTO log (slot, seq, pack, refs) VALUES (?, ?, ?, ?) ON CONFLICT (slot) DO UPDATE SET seq = excluded.seq, pack = excluded.pack, refs = excluded.refs",
      slot,
      seq,
      buffer(bytes),
      buffer(encodeRefList(refs)),
    );
    this.counts.walRows++;
    this.counts.sqliteRows++;
    this.remember({ slot, seq, byteLength: bytes.length, bytes, entries, refs });
  }

  private writeBatch(objects: Pending[], refs: Map<string, Uint8Array>, generation: number): Promise<void> {
    const write = this.writes.then(() => this.writeNow(objects, [...refs], generation));
    this.writes = write.catch(() => {
      this.brokenGeneration = generation;
    });
    return write;
  }

  private async writeNow(objects: Pending[], refs: [string, Uint8Array][], generation: number): Promise<void> {
    if (generation === this.brokenGeneration) throw new Error("an earlier write of this generation failed");
    const seeding = this.seedWanted && refs.length > 0 && objects.length > 0 && this.scope !== null && this.scope.lanes > 1;
    if (seeding) this.seedWanted = false;
    const { chunks, direct } = seeding ? { chunks: [] as Pending[][], direct: objects } : partitionForLog(objects);
    const rowsNeeded = Math.max(1, chunks.length);
    while (this.logBytes > LOG_BYTES_MAX || this.log.size + rowsNeeded > LOG_SLOTS) {
      await this.waitForFlushProgress();
    }
    if (direct.length > 0) {
      const { bytes, offsets } = encodePack(direct);
      const entries: PackEntry[] = direct.map((object, position) => ({ id: object.id, offset: offsets[position], length: object.bytes.length }));
      const published = await this.putPack(bytes, entries);
      this.counts.directPacks++;
      if (seeding) await this.publishSeed({ ...published, pack: bytes.length <= SEED_INLINE_BYTES_MAX ? bytes : null });
    }
    const encoded = chunks.map((chunk) => {
      const { bytes, offsets } = encodePack(chunk);
      const entries: PackEntry[] = chunk.map((object, position) => ({ id: object.id, offset: offsets[position], length: object.bytes.length }));
      return { bytes, entries };
    });
    const pendingRows: { slot: number; seq: number; bytes: Uint8Array; entries: PackEntry[]; refs: [string, Uint8Array][] }[] = [];
    const claimed = new Set<number>(this.usedSlots);
    let nextSeq = this.nextSeq;
    for (let index = 0; index < rowsNeeded; index++) {
      const seq = nextSeq++;
      let slot = seq % LOG_SLOTS;
      while (claimed.has(slot)) slot = (slot + 1) % LOG_SLOTS;
      claimed.add(slot);
      const rowBytes = encoded.length === 0 ? new Uint8Array(0) : encoded[index].bytes;
      const rowEntries = encoded.length === 0 ? [] : encoded[index].entries;
      const rowRefs = index === rowsNeeded - 1 ? refs : [];
      pendingRows.push({ slot, seq, bytes: rowBytes, entries: rowEntries, refs: rowRefs });
    }
    const wasEmpty = this.log.size === 0;
    this.ctx.storage.transactionSync(() => {
      for (const row of pendingRows) {
        this.ctx.storage.sql.exec(
          "INSERT INTO log (slot, seq, pack, refs) VALUES (?, ?, ?, ?) ON CONFLICT (slot) DO UPDATE SET seq = excluded.seq, pack = excluded.pack, refs = excluded.refs",
          row.slot,
          row.seq,
          buffer(row.bytes),
          buffer(encodeRefList(row.refs)),
        );
      }
    });
    this.nextSeq = nextSeq;
    this.counts.walRows += pendingRows.length;
    this.counts.sqliteRows += pendingRows.length;
    for (const row of pendingRows) {
      this.remember({ slot: row.slot, seq: row.seq, byteLength: row.bytes.length, bytes: row.bytes, entries: row.entries, refs: row.refs });
    }
    if (this.logBytes >= FLUSH_BYTES_MIN || this.log.size >= LOG_SLOTS / 4) {
      void this.startFlush(false);
    } else if (wasEmpty && !this.alarmSet) {
      this.alarmSet = true;
      void this.ctx.storage.setAlarm(Date.now() + FLUSH_INTERVAL_MS);
    }
  }

  private async putPack(bytes: Uint8Array, entries: PackEntry[]): Promise<{ key: string; index: EncodedIndex }> {
    const key = this.repo + "/packs/" + crypto.randomUUID();
    await withRetry(R2_RETRY_MAX, R2_RETRY_BASE_MS, () => this.env.OBJECTS.put(key, bytes));
    return { key, index: this.indexPack(key, entries) };
  }

  private async publishSeed(manifest: SeedManifest): Promise<void> {
    try {
      await withRetry(R2_RETRY_MAX, R2_RETRY_BASE_MS, () => this.env.OBJECTS.put(this.repo + SEED_KEY_SUFFIX, encodeSeed(manifest)));
      keepSeed(this.repo, manifest);
      this.counts.seedPublishes++;
    } catch (error) {
      console.error("publishing the seed index failed: " + String(error));
    }
  }

  private seedManifest(): Promise<SeedManifest | null> {
    const repo = this.repo;
    const known = seedManifests.get(repo);
    if (known !== undefined) return Promise.resolve(known);
    const loading = seedLoads.get(repo);
    if (loading !== undefined) return loading;
    if (Date.now() - this.seedCheckedMs < SEED_RECHECK_MS) return Promise.resolve(null);
    const bucket = this.env.OBJECTS;
    const load = (async (): Promise<SeedManifest | null> => {
      try {
        const object = await withRetry(R2_RETRY_MAX, R2_RETRY_BASE_MS, () => bucket.get(repo + SEED_KEY_SUFFIX));
        this.counts.seedLoads++;
        if (object === null) return null;
        const manifest = decodeSeed(new Uint8Array(await object.arrayBuffer()));
        keepSeed(repo, manifest);
        return manifest;
      } catch {
        return null;
      } finally {
        this.seedCheckedMs = Date.now();
        seedLoads.delete(repo);
      }
    })();
    seedLoads.set(repo, load);
    return load;
  }

  private async readSeed(wanted: string[]): Promise<[string, Uint8Array][]> {
    const manifest = await this.seedManifest();
    if (manifest === null) return [];
    const slices: PackSlice[] = [];
    for (const id of wanted) {
      const located = findIn(manifest.index, id);
      if (located !== null) slices.push({ id, offset: located.offset, length: located.length });
    }
    this.counts.seedReads++;
    if (slices.length === 0) return [];
    const found: [string, Uint8Array][] = [];
    const pack = manifest.pack;
    if (pack !== null) {
      for (const slice of slices) {
        if (slice.offset + slice.length > pack.length) throw new Error("seed slice past the seed pack");
        found.push([slice.id, pack.subarray(slice.offset, slice.offset + slice.length)]);
      }
      this.counts.seedHits += found.length;
      return found;
    }
    try {
      await this.readRanges(new Map([[manifest.key, slices]]), found);
    } catch {
      if (seedManifests.get(this.repo) === manifest) forgetSeed(this.repo);
      return [];
    }
    this.counts.seedHits += found.length;
    return found;
  }

  private indexPack(key: string, entries: PackEntry[]): EncodedIndex {
    const index = encodeIndex(entries);
    const seq = this.ctx.storage.sql
      .exec<{ seq: number }>("INSERT INTO packindex (key, fingerprints, entries) VALUES (?, ?, ?) RETURNING seq", key, buffer(index.fingerprints), buffer(index.entries))
      .one().seq;
    this.counts.sqliteRows++;
    this.index?.add(seq, index.fingerprints);
    this.cachePackIndex(seq, key, index);
    return index;
  }

  private cachePackIndex(seq: number, key: string, index: EncodedIndex): void {
    this.packIndexes.delete(seq);
    this.packIndexes.set(seq, { key, index });
    for (const oldest of this.packIndexes.keys()) {
      if (this.packIndexes.size <= INDEX_CACHED_PACKS_MAX) break;
      this.packIndexes.delete(oldest);
    }
  }

  private wakeFlushWaiters(): void {
    if (this.flushWaiters.length === 0) return;
    const waiters = this.flushWaiters.splice(0);
    for (const wake of waiters) wake();
  }

  private waitForFlushProgress(): Promise<void> {
    void this.startFlush(false);
    return new Promise((resolve) => this.flushWaiters.push(resolve));
  }

  private startFlush(all: boolean): Promise<void> {
    if (all) this.flushAll = true;
    if (this.flushing === null) {
      const run = this.flushLoop().finally(() => {
        this.flushing = null;
        this.flushAll = false;
        this.wakeFlushWaiters();
      });
      this.flushing = run;
      this.ctx.waitUntil(run.catch(() => {}));
    }
    return this.flushing;
  }

  private readLogBytes(batch: LogBatch): Uint8Array {
    if (batch.bytes !== null) return batch.bytes;
    const row = this.ctx.storage.sql.exec<{ pack: ArrayBuffer }>("SELECT pack FROM log WHERE slot = ? AND seq = ?", batch.slot, batch.seq).one();
    return new Uint8Array(row.pack);
  }

  private async flushLoop(): Promise<void> {
    const delay = Number(this.env.FLUSH_DELAY_MS ?? 0);
    while (this.log.size > 0 && (this.flushAll || this.logBytes >= FLUSH_BYTES_MIN || this.log.size >= LOG_SLOTS / 4 || this.flushWaiters.length > 0)) {
      if (delay > 0) await new Promise((resolve) => setTimeout(resolve, delay));
      const taken: LogBatch[] = [];
      let bytes = 0;
      for (const batch of this.log.values()) {
        if (taken.length > 0 && bytes + batch.byteLength > FLUSH_BYTES_MAX) break;
        taken.push(batch);
        bytes += batch.byteLength;
      }
      const entries: PackEntry[] = [];
      let base = 0;
      for (const batch of taken) {
        for (const entry of batch.entries) entries.push({ id: entry.id, offset: base + entry.offset, length: entry.length });
        base += batch.byteLength;
      }
      const refs = new Map<string, Uint8Array>();
      for (const batch of taken) for (const [name, hash] of batch.refs) refs.set(name, hash);
      const started = Date.now();
      const key = this.repo + "/packs/" + crypto.randomUUID();
      const mirrorRefs = this.env.MIRROR_REFS !== "0";
      const batchPacks = taken.map((batch) => this.readLogBytes(batch));
      const warm: Pending[] = [];
      for (let position = taken.length - 1; position >= 0; position--) {
        const batch = taken[position];
        const packBytes = batchPacks[position];
        for (const entry of batch.entries) if (entry.length <= WARM_OBJECT_BYTES_MAX) warm.push({ id: entry.id, bytes: packBytes.subarray(entry.offset, entry.offset + entry.length) });
      }
      const warmBytes = warm.length > 0 ? encodeWarm(warm) : null;
      const packed = bytes > 0 ? concat(batchPacks) : null;
      const puts: Promise<unknown>[] = [];
      if (packed !== null) puts.push(this.env.OBJECTS.put(key, packed));
      if (mirrorRefs) for (const [name, hash] of refs) puts.push(this.env.OBJECTS.put(this.repo + "/refs/" + name, hash));
      if (puts.length > 0) {
        try {
          await Promise.all(puts);
        } catch (error) {
          this.counts.flushFailures++;
          console.error("pack flush failed, retrying: " + String(error));
          await new Promise((resolve) => setTimeout(resolve, FLUSH_RETRY_MS));
          continue;
        }
        if (mirrorRefs) this.counts.mirrorPuts += refs.size;
      }
      const last = taken[taken.length - 1].seq;
      const sql = this.ctx.storage.sql;
      this.ctx.storage.transactionSync(() => {
        if (bytes > 0) this.indexPack(key, entries);
        for (const [name, hash] of refs) sql.exec("INSERT INTO refs (name, hash) VALUES (?, ?) ON CONFLICT (name) DO UPDATE SET hash = excluded.hash", name, buffer(hash));
        sql.exec("INSERT INTO meta (key, value) VALUES ('flushed', ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value", String(last));
        if (warmBytes !== null) sql.exec("INSERT INTO warm (seq, objects) VALUES (0, ?) ON CONFLICT (seq) DO UPDATE SET objects = excluded.objects", buffer(warmBytes));
      });
      this.counts.sqliteRows += refs.size + 1 + (warmBytes !== null ? 1 : 0);
      if (warmBytes !== null) this.counts.warmRows++;
      for (const batch of taken) {
        this.log.delete(batch.seq);
        this.usedSlots.delete(batch.slot);
        this.logBytes -= batch.byteLength;
        if (batch.bytes !== null) {
          this.logRamBytes -= batch.bytes.length;
          trackLogRam(-batch.bytes.length);
        }
        for (const entry of batch.entries) {
          if (batch.bytes !== null) {
            const held = this.logObjects.get(entry.id);
            if (held !== undefined && held.buffer === batch.bytes.buffer) this.logObjects.delete(entry.id);
          }
          const spilled = this.logSpilled.get(entry.id);
          if (spilled !== undefined && spilled.seq === batch.seq) this.logSpilled.delete(entry.id);
        }
      }
      this.counts.flushes++;
      this.counts.flushMs += Date.now() - started;
      this.wakeFlushWaiters();
    }
    if (this.log.size > 0 && !this.alarmSet) {
      this.alarmSet = true;
      void this.ctx.storage.setAlarm(Date.now() + FLUSH_INTERVAL_MS);
    }
  }

  async alarm(): Promise<void> {
    this.alarmSet = false;
    if (this.log.size > 0) await this.startFlush(true);
    if (this.log.size > 0) {
      if (!this.alarmSet) {
        this.alarmSet = true;
        await this.ctx.storage.setAlarm(Date.now() + FLUSH_INTERVAL_MS);
      }
      return;
    }
    if (this.scope?.lane === 0 && this.trainOffer !== null && this.combiner !== null && this.combiner.dictionary() === null) {
      if (this.combiner.isIdle()) {
        const ids = this.trainOffer;
        this.trainOffer = null;
        await this.combiner.trainOffline(ids, scratchEngines()).catch((error) => console.error("offline dictionary train failed: " + String(error)));
        await this.combiner.settled();
        if (this.log.size > 0) await this.startFlush(true);
      } else if (!this.alarmSet) {
        this.alarmSet = true;
        await this.ctx.storage.setAlarm(Date.now() + TRAIN_IDLE_DELAY_MS);
      }
    }
  }

  private loadIndex(): PackIndex {
    if (this.index !== null) return this.index;
    const index = new PackIndex();
    for (const row of this.ctx.storage.sql.exec<{ seq: number; fingerprints: ArrayBuffer }>("SELECT seq, fingerprints FROM packindex ORDER BY seq")) {
      index.add(row.seq, new Uint8Array(row.fingerprints));
    }
    this.counts.indexLoads++;
    this.index = index;
    return index;
  }

  private packIndex(seq: number): { key: string; index: EncodedIndex } {
    const cached = this.packIndexes.get(seq);
    if (cached !== undefined) return cached;
    const row = this.ctx.storage.sql
      .exec<{ key: string; fingerprints: ArrayBuffer; entries: ArrayBuffer }>("SELECT key, fingerprints, entries FROM packindex WHERE seq = ?", seq)
      .one();
    const loaded = { key: row.key, index: { fingerprints: new Uint8Array(row.fingerprints), entries: new Uint8Array(row.entries) } };
    this.cachePackIndex(seq, row.key, loaded.index);
    return loaded;
  }

  private stored(id: string): boolean {
    if (this.logObjects.has(id) || this.logSpilled.has(id)) return true;
    for (const seq of this.loadIndex().candidates(id)) if (findIn(this.packIndex(seq).index, id) !== null) return true;
    return false;
  }

  private locate(id: string): { key: string; offset: number; length: number; index?: EncodedIndex } | null {
    const index = this.loadIndex();
    for (const seq of index.candidates(id).sort((left, right) => left - right)) {
      const pack = this.packIndex(seq);
      const found = findIn(pack.index, id);
      if (found !== null) return { key: pack.key, ...found, index: pack.index };
    }
    if (index.oldestPack > 0) {
      this.counts.oldPackScans++;
      for (const row of this.ctx.storage.sql.exec<{ key: string; fingerprints: ArrayBuffer; entries: ArrayBuffer }>(
        "SELECT key, fingerprints, entries FROM packindex WHERE seq < ? ORDER BY seq",
        index.oldestPack,
      )) {
        const found = findIn({ fingerprints: new Uint8Array(row.fingerprints), entries: new Uint8Array(row.entries) }, id);
        if (found !== null) return { key: row.key, ...found };
      }
    }
    if (!this.legacyIndex) return null;
    const sql = this.ctx.storage.sql;
    const row = sql.exec<{ pack: number; offset: number; length: number }>("SELECT pack, offset, length FROM objects WHERE id = ?", id).toArray()[0];
    if (row === undefined) return null;
    return { key: sql.exec<{ key: string }>("SELECT key FROM packs WHERE seq = ?", row.pack).one().key, offset: row.offset, length: row.length };
  }

  private async readIndexed(wanted: string[]): Promise<[string, Uint8Array][]> {
    const packs = new Map<string, { id: string; offset: number; length: number }[]>();
    const spilledByBatch = new Map<number, { slot: number; seq: number; items: { id: string; offset: number; length: number }[] }>();
    const found: [string, Uint8Array][] = [];
    const neighborBatches = new Set<number>();
    const neighborPacks = new Map<string, EncodedIndex>();
    for (const id of wanted) {
      const changeset = id.startsWith(CHANGESET_PREFIX);
      const held = this.logObjects.get(id);
      if (held !== undefined) {
        found.push([id, held]);
        this.counts.walHits++;
        if (changeset) for (const batch of this.log.values()) if (batch.bytes !== null && batch.bytes.buffer === held.buffer) neighborBatches.add(batch.seq);
        continue;
      }
      const spilled = this.logSpilled.get(id);
      if (spilled !== undefined) {
        let group = spilledByBatch.get(spilled.seq);
        if (group === undefined) {
          group = { slot: spilled.slot, seq: spilled.seq, items: [] };
          spilledByBatch.set(spilled.seq, group);
        }
        group.items.push({ id, offset: spilled.offset, length: spilled.length });
        this.counts.walHits++;
        if (changeset) neighborBatches.add(spilled.seq);
        continue;
      }
      const located = this.locate(id);
      if (located === null) continue;
      this.counts.indexHits++;
      const entries = packs.get(located.key) ?? [];
      entries.push({ id, offset: located.offset, length: located.length });
      packs.set(located.key, entries);
      if (changeset && located.index !== undefined) neighborPacks.set(located.key, located.index);
    }
    if (neighborBatches.size > 0 || neighborPacks.size > 0) this.addChangesetNeighbors(new Set(wanted), neighborBatches, neighborPacks, found, spilledByBatch, packs);
    for (const group of spilledByBatch.values()) {
      const row = this.ctx.storage.sql.exec<{ pack: ArrayBuffer }>("SELECT pack FROM log WHERE slot = ? AND seq = ?", group.slot, group.seq).toArray()[0];
      if (row === undefined) continue;
      const packBytes = new Uint8Array(row.pack);
      for (const item of group.items) found.push([item.id, packBytes.slice(item.offset, item.offset + item.length)]);
    }
    await this.readRanges(packs, found);
    return found;
  }

  private addChangesetNeighbors(
    taken: Set<string>,
    batches: Set<number>,
    packIndexes: Map<string, EncodedIndex>,
    found: [string, Uint8Array][],
    spilledByBatch: Map<number, { slot: number; seq: number; items: { id: string; offset: number; length: number }[] }>,
    packs: Map<string, { id: string; offset: number; length: number }[]>,
  ): void {
    let added = 0;
    const take = (id: string): boolean => {
      if (added >= CHANGESET_NEIGHBORS_MAX || taken.has(id)) return false;
      taken.add(id);
      added++;
      return true;
    };
    for (const seq of batches) {
      const batch = this.log.get(seq);
      if (batch === undefined) continue;
      for (const entry of batch.entries) {
        if (!entry.id.startsWith(CHANGESET_PREFIX) || !take(entry.id)) continue;
        if (batch.bytes !== null) {
          found.push([entry.id, batch.bytes.subarray(entry.offset, entry.offset + entry.length)]);
          continue;
        }
        let group = spilledByBatch.get(seq);
        if (group === undefined) {
          group = { slot: batch.slot, seq, items: [] };
          spilledByBatch.set(seq, group);
        }
        group.items.push({ id: entry.id, offset: entry.offset, length: entry.length });
      }
    }
    if (batches.size > 0 && this.log.size > batches.size) {
      let extraCount = 0;
      let extraBytes = 0;
      const ordered = [...this.log.values()];
      for (let index = ordered.length - 1; index >= 0 && extraCount < LOG_CHANGESET_NEIGHBORS_MAX && extraBytes < LOG_CHANGESET_NEIGHBORS_BYTES_MAX; index--) {
        const batch = ordered[index];
        if (batch.bytes === null || batches.has(batch.seq)) continue;
        for (const entry of batch.entries) {
          if (extraCount >= LOG_CHANGESET_NEIGHBORS_MAX || extraBytes >= LOG_CHANGESET_NEIGHBORS_BYTES_MAX) break;
          if (!entry.id.startsWith(CHANGESET_PREFIX) || !take(entry.id)) continue;
          found.push([entry.id, batch.bytes.subarray(entry.offset, entry.offset + entry.length)]);
          extraCount++;
          extraBytes += entry.length;
        }
      }
    }
    for (const [key, index] of packIndexes) {
      const entries = packs.get(key) ?? [];
      for (let at = 0; at + INDEX_ENTRY_BYTES <= index.entries.length; at += INDEX_ENTRY_BYTES) {
        if (index.entries[at] !== INDEX_TAG_CHANGESET) continue;
        const id = CHANGESET_PREFIX + toHex(index.entries.subarray(at + 2, at + 34));
        if (!take(id)) continue;
        const view = new DataView(index.entries.buffer, index.entries.byteOffset + at + 34, 8);
        entries.push({ id, offset: view.getUint32(0, true), length: view.getUint32(4, true) });
      }
      packs.set(key, entries);
    }
    this.counts.changesetNeighbors += added;
  }

  private async readRanges(packs: Map<string, PackSlice[]>, found: [string, Uint8Array][]): Promise<void> {
    const ranges: { key: string; entries: { id: string; offset: number; length: number }[] }[] = [];
    for (const [key, entries] of packs) {
      entries.sort((left, right) => left.offset - right.offset);
      let run: { id: string; offset: number; length: number }[] = [];
      for (const entry of entries) {
        const end = run.length === 0 ? 0 : run[run.length - 1].offset + run[run.length - 1].length;
        if (run.length > 0 && entry.offset - end > PACK_READ_GAP_BYTES_MAX) {
          ranges.push({ key, entries: run });
          run = [];
        }
        run.push(entry);
      }
      if (run.length > 0) ranges.push({ key, entries: run });
    }
    const started = Date.now();
    await Promise.all(
      ranges.map(async ({ key, entries }) => {
        const low = entries[0].offset;
        const high = Math.max(...entries.map((entry) => entry.offset + entry.length));
        const object = await withRetry(R2_RETRY_MAX, R2_RETRY_BASE_MS, () => this.env.OBJECTS.get(key, { range: { offset: low, length: high - low } }));
        this.counts.packReads++;
        if (object === null) throw new Error("indexed pack " + key + " is missing");
        const bytes = new Uint8Array(await object.arrayBuffer());
        for (const entry of entries) found.push([entry.id, bytes.slice(entry.offset - low, entry.offset - low + entry.length)]);
      }),
    );
    this.counts.packReadMs += Date.now() - started;
  }

  private async fetchSibling(lane: number, ids: string[]): Promise<[string, Uint8Array][]> {
    const scope = this.scope!;
    for (let attempt = 0; attempt < SIBLING_RETRY_MAX; attempt++) {
      try {
        const answer = (await this.stub(lane).objects(scopeOf(scope.repo, scope.lanes, lane), ids, true)) as [string, Uint8Array][];
        this.counts.siblingReads++;
        return answer;
      } catch (error) {
        if (attempt + 1 < SIBLING_RETRY_MAX) {
          const delayMs = SIBLING_RETRY_BASE_MS * (1 << attempt) + Math.floor(Math.random() * SIBLING_RETRY_BASE_MS);
          await new Promise((resolve) => setTimeout(resolve, delayMs));
        } else {
          console.error("sibling read from lane " + lane + " failed: " + String(error));
        }
      }
    }
    return [];
  }

  private async readEverywhere(ids: string[]): Promise<[string, Uint8Array][]> {
    const found = await this.readIndexed(ids);
    const scope = this.scope;
    if (scope === null || scope.lanes === 1 || found.length === ids.length) return found;
    const have = new Set(found.map(([id]) => id));
    let rest = ids.filter((id) => !have.has(id));
    if (scope.hint !== scope.lane) {
      for (const [id, bytes] of await this.readSeed(rest)) {
        if (have.has(id)) continue;
        have.add(id);
        found.push([id, bytes]);
      }
      rest = rest.filter((id) => !have.has(id));
      if (rest.length === 0) return found;
    }
    const tried = new Set<number>([scope.lane]);
    const accept = (lane: number, answer: [string, Uint8Array][]): void => {
      if (answer.length === 0) return;
      this.lastSiblingLane = lane;
      for (const [id, bytes] of answer) {
        if (have.has(id)) continue;
        have.add(id);
        found.push([id, bytes]);
      }
      rest = rest.filter((id) => !have.has(id));
    };
    const tryLane = async (lane: number): Promise<void> => {
      if (tried.has(lane) || rest.length === 0) return;
      tried.add(lane);
      accept(lane, await this.fetchSibling(lane, rest));
    };
    if (this.lastSiblingLane !== null) await tryLane(this.lastSiblingLane);
    if (rest.length > 0 && scope.hint !== undefined) await tryLane(scope.hint);
    if (rest.length > 0 && rest.some((id) => id.startsWith("derived-"))) await tryLane(0);
    if (rest.length > 0) await tryLane(laneOf("main", scope.lanes));
    if (rest.length === 0) return found;
    const others = Array.from({ length: scope.lanes }, (_, lane) => lane).filter((lane) => !tried.has(lane));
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
        while (!settled && active < FANOUT_CONCURRENCY && nextIndex < others.length) {
          const lane = others[nextIndex++];
          const wanted = rest;
          active++;
          void this.fetchSibling(lane, wanted)
            .then((answer) => {
              if (!settled && answer.length > 0) {
                accept(lane, answer);
                if (rest.length === 0) finish();
              }
            })
            .finally(() => {
              active--;
              if (settled) return;
              if (nextIndex < others.length) pump();
              else if (active === 0) finish();
            });
        }
        if (!settled && active === 0) finish();
      };
      pump();
    });
    return found;
  }

  async objects(scope: Scope, ids: string[], local = false): Promise<[string, Uint8Array][]> {
    this.counts.rpc++;
    this.rpcs.objects++;
    this.counts.lookasides++;
    const combiner = this.open(scope);
    const found: [string, Uint8Array][] = [];
    const rest: string[] = [];
    for (const id of ids) {
      const bytes = combiner.object(id);
      if (bytes !== undefined) found.push([id, bytes]);
      else rest.push(id);
    }
    if (rest.length > 0) found.push(...(await (local ? this.readIndexed(rest) : this.readEverywhere(rest))));
    return found.map(([id, bytes]) => [id, own(bytes)]);
  }

  async dictionaryOrTrain(scope: Scope): Promise<{ hash: Uint8Array | null; train: string[] | null }> {
    this.counts.rpc++;
    this.rpcs.dictionaryOrTrain++;
    const combiner = this.open(scope);
    return { hash: combiner.dictionary(), train: null };
  }

  async adopt(scope: Scope, dictionary: Uint8Array): Promise<void> {
    this.counts.rpc++;
    this.rpcs.adopt++;
    this.open(scope).offerTrained(dictionary);
  }

  async dictionary(scope: Scope): Promise<Uint8Array | null> {
    this.counts.rpc++;
    this.rpcs.dictionary++;
    return this.open(scope).dictionary();
  }

  async stats(scope: Scope): Promise<string> {
    const combiner = this.open(scope);
    const lines = Object.entries(this.counts).map(([key, value]) => "repo_" + key + " " + value);
    lines.push("repo_ws_inflight " + this.wsInflight, "repo_ws_inflight_bytes " + this.wsInflightBytes);
    lines.push("repo_wasm_bytes_max " + engines().memoryBytes(), "repo_seed_cache_bytes_max " + seedCacheBytes, "repo_log_ram_bytes_max " + isolateLogRamBytesMax);
    for (const [method, count] of Object.entries(this.rpcs)) lines.push("repo_rpc_" + method + " " + count);
    return combiner.stats() + lines.join("\n") + "\n" + (this.live?.stats() ?? "");
  }

  async fetch(request: Request): Promise<Response> {
    const routed = route(new URL(request.url).pathname);
    if (routed === null) return new Response("no route", { status: 404 });
    if (routed.path === LIVE_PATH) {
      this.open(scopeOf(routed.repo, Math.max(this.laneCount, 1), 0));
      return this.live!.accept(request);
    }
    if (routed.path === WS_WRITE_PATH) {
      if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") return new Response("want a WebSocket upgrade", { status: 426 });
      const lanes = Number(request.headers.get(WS_LANES_HEADER) ?? Math.max(this.laneCount, 1));
      const lane = Number(request.headers.get(WS_LANE_HEADER) ?? 0);
      const hintRaw = request.headers.get(WS_HINT_HEADER);
      const hint = hintRaw !== null ? Number(hintRaw) : undefined;
      this.open(scopeOf(routed.repo, lanes, lane, hint));
      const pair = new WebSocketPair();
      const [client, server] = Object.values(pair);
      this.ctx.acceptWebSocket(server, [WS_WRITE_TAG]);
      this.ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
      const meta: WsWriteMeta = {
        repo: routed.repo,
        lanes,
        lane,
        hint,
        auth: this.env.NV_AUTH_KEYS ? (request.headers.get("authorization") ?? "") : "",
      };
      server.serializeAttachment(meta);
      return new Response(null, { status: 101, webSocket: client });
    }
    return new Response("no route", { status: 404 });
  }

  private wsMeta(socket: WebSocket): WsWriteMeta | null {
    const known = this.wsMetas.get(socket);
    if (known !== undefined) return known;
    if (!this.ctx.getTags(socket).includes(WS_WRITE_TAG)) return null;
    const meta = socket.deserializeAttachment() as WsWriteMeta | null;
    if (meta !== null) this.wsMetas.set(socket, meta);
    return meta;
  }

  private wsSink(socket: WebSocket): Sink {
    const known = this.wsSinks.get(socket);
    if (known !== undefined) return known;
    const sink: Sink = {
      settle: (entry: Queued, answer: Answer): void => {
        this.wsInflight--;
        this.wsInflightBytes -= entry.body.length;
        this.wsMark(socket, -1);
        this.wsAnswer(socket, entry.slot, answer.status, answer.body);
      },
    };
    this.wsSinks.set(socket, sink);
    return sink;
  }

  private wsMark(socket: WebSocket, delta: number): void {
    const before = this.wsBusy.get(socket) ?? 0;
    const after = before + delta;
    if (after <= 0) this.wsBusy.delete(socket);
    else this.wsBusy.set(socket, after);
    if ((before === 0) === (after === 0)) return;
    const meta = this.wsMeta(socket);
    if (meta === null) return;
    try {
      socket.serializeAttachment({ ...meta, busy: after > 0 });
    } catch {}
  }

  private wsAnswer(socket: WebSocket, tag: number, status: number, body: Uint8Array): void {
    const queued = this.wsOut.get(socket);
    if (queued === undefined) this.wsOut.set(socket, [{ tag, status, body }]);
    else queued.push({ tag, status, body });
    if (this.wsFlushing) return;
    this.wsFlushing = true;
    queueMicrotask(() => this.wsFlush());
  }

  private wsFlush(): void {
    this.wsFlushing = false;
    const out = this.wsOut;
    this.wsOut = new Map();
    for (const [socket, answers] of out) {
      let start = 0;
      while (start < answers.length) {
        let end = start + 1;
        let bytes = 8 + WS_FRAME_HEADER_BYTES + answers[start].body.length;
        while (end < answers.length && bytes + WS_FRAME_HEADER_BYTES + answers[end].body.length <= WS_SEND_BYTES_MAX) {
          bytes += WS_FRAME_HEADER_BYTES + answers[end].body.length;
          end++;
        }
        const chunk = answers.slice(start, end);
        start = end;
        try {
          socket.send(chunk.length === 1 ? encodeWsWriteResponse(chunk[0].tag, chunk[0].status, chunk[0].body) : encodeWsWriteFrames(chunk));
        } catch (error) {
          this.counts.wsSendFailures++;
          console.error("ws send of " + chunk.length + " answers failed: " + String(error));
          try {
            socket.close(1011, "answer send failed");
          } catch {}
          break;
        }
      }
    }
  }

  webSocketMessage(socket: WebSocket, message: string | ArrayBuffer): void {
    if (!(message instanceof ArrayBuffer) || message.byteLength < 4) return;
    const first = new DataView(message).getUint32(0, true);
    const writes = first === WS_FRAMES_TAG ? decodeWsWriteFrames(message, WRITES_BATCH_MAX) : [{ tag: first, body: new Uint8Array(message, 4) }];
    if (writes === null) {
      this.counts.wsBadFrames++;
      try {
        socket.close(1007, "invalid write frame");
      } catch {}
      return;
    }
    const meta = this.wsMeta(socket);
    if (meta === null) {
      if (this.ctx.getTags(socket).includes(WS_WRITE_TAG)) for (const write of writes) this.wsAnswer(socket, write.tag, 500, encoder.encode("missing socket scope"));
      return;
    }
    if (first === WS_FRAMES_TAG && message.byteLength > WS_WRITE_FRAME_BYTES_MAX) {
      for (const write of writes) this.wsAnswer(socket, write.tag, 413, encoder.encode("write frame larger than " + WS_WRITE_FRAME_BYTES_MAX + " bytes"));
      return;
    }
    const scope = scopeOf(meta.repo, meta.lanes, meta.lane, meta.hint);
    const combiner = this.open(scope);
    let accepted = 0;
    for (const write of writes) if (this.wsWrite(socket, meta, scope, combiner, write.tag, write.body)) accepted++;
    if (accepted > 0) void this.adoptDictionary(combiner, scope).catch(() => {});
  }

  private wsWrite(socket: WebSocket, meta: WsWriteMeta, scope: Scope, combiner: Combiner, tag: number, body: Uint8Array): boolean {
    let landsOn: string | null = null;
    try {
      landsOn = writeLandRef(body);
    } catch {
      this.wsAnswer(socket, tag, 400, encoder.encode("invalid write request"));
      return false;
    }
    if (landsOn === null || laneOf(landsOn, scope.lanes) !== scope.lane) {
      this.wsAnswer(socket, tag, 400, encoder.encode("write ref does not belong to this lane"));
      return false;
    }
    if (this.env.NV_AUTH_KEYS !== undefined && this.env.NV_AUTH_KEYS !== "") {
      const input = encodeAuthorize(this.env.NV_AUTH_KEYS, scope.repo, Date.now() / 1000, meta.auth, "POST", "/v1/write", body);
      const refused = engines().authorize(input);
      if (refused !== null) {
        this.wsAnswer(socket, tag, refused.status, refused.body);
        return false;
      }
    }
    if (this.wsInflight >= WS_INFLIGHT_MAX || this.wsInflightBytes + body.length > WS_INFLIGHT_BYTES_MAX) {
      this.wsAnswer(socket, tag, 503, encoder.encode("too many writes in flight"));
      return false;
    }
    this.rpcs.wsWrite++;
    if (isSeedWrite(body)) this.seedWanted = true;
    this.wsInflight++;
    this.wsInflightBytes += body.length;
    this.wsMark(socket, 1);
    combiner.enqueue("POST", "/v1/write", body, this.wsSink(socket), tag);
    return true;
  }

  webSocketClose(socket: WebSocket, code: number): void {
    this.wsOut.delete(socket);
    this.wsBusy.delete(socket);
    try {
      socket.close(code === 1005 || code === 1006 ? 1000 : code, "closed");
    } catch {}
  }

  webSocketError(socket: WebSocket): void {
    this.wsOut.delete(socket);
    this.wsBusy.delete(socket);
    try {
      socket.close(1011, "error");
    } catch {}
  }
}
