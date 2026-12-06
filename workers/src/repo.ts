import { DurableObject } from "cloudflare:workers";
import { type Answer, concat, toHex } from "./codec";
import { Combiner, type RepoStorage, type Seed } from "./combiner";
import { ObjectCache, type Pending } from "./objects";
import { type PackEntry, encodePack, indexPack } from "./pack";
import { type Env, engines, route } from "./serve";
import { LIVE_PATH, RepoLive } from "./ui/live";

export const LEGACY_REF_PREFIX = "ref/";
export const WARM_ROWS_MAX = 64;
export const WARM_ROW_BYTES_MAX = 1024 * 1024;
export const MIRROR_INTERVAL_MS = 1000;
export const WAL_ROW_BYTES_MAX = 1536 * 1024;
export const WAL_BYTES_MAX = 16 * 1024 * 1024;
export const FLUSH_BYTES_MAX = 8 * 1024 * 1024;
export const FLUSH_RETRY_MS = 1000;
export const FLUSH_ALARM_MS = 5000;

interface WalPack {
  bytes: Uint8Array;
  entries: PackEntry[];
}

export interface Landed {
  answer: Answer;
  dictionary: Uint8Array | null;
  objects: Seed[];
}

const LANDED_CHANGESET_OFFSET = 1;
const HASH_BYTES = 32;

const encoder = new TextEncoder();
const decoder = new TextDecoder();

function buffer(bytes: Uint8Array): ArrayBuffer {
  return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) as ArrayBuffer;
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

export class RepoObject extends DurableObject<Env> {
  private refs = new Map<string, Uint8Array>();
  private combiner: Combiner | null = null;
  private live: RepoLive | null = null;
  private warmed: Pending[] = [];
  private mirrorPending = new Map<string, Uint8Array>();
  private mirroring = false;
  private repo = "";
  private walPacks = new Map<number, WalPack>();
  private walObjects = new Map<string, Uint8Array>();
  private walBytes = 0;
  private flushing: Promise<void> | null = null;
  readonly counts = { rpc: 0, mirrorPuts: 0, warmRows: 0, warmLoaded: 0, lookasides: 0, indexHits: 0, packReads: 0, packReadMs: 0, sqliteRows: 0, walRows: 0, walHits: 0, walBytesMax: 0, flushes: 0, flushMs: 0, flushFailures: 0, directPacks: 0 };

  constructor(state: DurableObjectState, env: Env) {
    super(state, env);
    void state.blockConcurrencyWhile(async () => {
      const sql = state.storage.sql;
      sql.exec("CREATE TABLE IF NOT EXISTS refs (name TEXT PRIMARY KEY, hash BLOB NOT NULL)");
      sql.exec("CREATE TABLE IF NOT EXISTS warm (seq INTEGER PRIMARY KEY AUTOINCREMENT, objects BLOB NOT NULL)");
      sql.exec("CREATE TABLE IF NOT EXISTS packs (seq INTEGER PRIMARY KEY AUTOINCREMENT, key TEXT NOT NULL UNIQUE)");
      sql.exec("CREATE TABLE IF NOT EXISTS objects (id TEXT PRIMARY KEY, pack INTEGER NOT NULL, offset INTEGER NOT NULL, length INTEGER NOT NULL) WITHOUT ROWID");
      sql.exec("CREATE TABLE IF NOT EXISTS wal (seq INTEGER PRIMARY KEY AUTOINCREMENT, pack BLOB NOT NULL)");
      sql.exec("CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)");
      this.repo = sql.exec<{ value: string }>("SELECT value FROM meta WHERE key = 'repo'").toArray()[0]?.value ?? "";
      for (const row of sql.exec<{ seq: number; pack: ArrayBuffer }>("SELECT seq, pack FROM wal ORDER BY seq").toArray()) this.remember(row.seq, new Uint8Array(row.pack));
      if (this.walPacks.size > 0) await state.storage.setAlarm(Date.now() + 1);
      for (const row of sql.exec<{ name: string; hash: ArrayBuffer }>("SELECT name, hash FROM refs")) this.refs.set(row.name, new Uint8Array(row.hash));
      if (this.refs.size === 0) {
        const legacy = await state.storage.list<Uint8Array>({ prefix: LEGACY_REF_PREFIX });
        for (const [key, hash] of legacy) {
          const name = key.slice(LEGACY_REF_PREFIX.length);
          this.refs.set(name, new Uint8Array(hash));
          sql.exec("INSERT INTO refs (name, hash) VALUES (?, ?)", name, buffer(new Uint8Array(hash)));
        }
      }
      for (const row of sql.exec<{ objects: ArrayBuffer }>("SELECT objects FROM warm ORDER BY seq")) this.warmed.push(...decodeWarm(new Uint8Array(row.objects)));
      this.counts.warmLoaded = this.warmed.length;
    });
  }

  private open(repo: string): Combiner {
    if (this.combiner !== null) return this.combiner;
    if (this.repo !== repo) {
      this.ctx.storage.sql.exec("INSERT INTO meta (key, value) VALUES ('repo', ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value", repo);
      this.counts.sqliteRows++;
    }
    this.repo = repo;
    const cache = new ObjectCache(Number(this.env.REPO_CACHE_BYTES_MAX));
    for (const object of this.warmed) cache.set(object.id, object.bytes);
    this.warmed = [];
    const combiner = new Combiner(engines, this.env.OBJECTS, this.storage(), this.refs, cache, repo);
    this.combiner = combiner;
    this.live = new RepoLive(this.ctx, repo, this.refs, this.env.HUB, (call) => combiner.read(call));
    combiner.onPublish = (changes, batch, answers) => this.live?.published(changes, batch, answers);
    return combiner;
  }

  private storage(): RepoStorage {
    const sql = this.ctx.storage.sql;
    return {
      writePack: (objects) => this.writePack(objects),
      readIndexed: (ids) => this.readIndexed(ids),
      publish: (changes) => {
        this.counts.sqliteRows += changes.size;
        for (const [name, hash] of changes) {
          sql.exec("INSERT INTO refs (name, hash) VALUES (?, ?) ON CONFLICT (name) DO UPDATE SET hash = excluded.hash", name, buffer(hash));
        }
      },
      warm: (objects) => {
        if (objects.length === 0) return;
        sql.exec("INSERT INTO warm (objects) VALUES (?)", buffer(encodeWarm(objects)));
        sql.exec("DELETE FROM warm WHERE seq <= (SELECT MAX(seq) FROM warm) - ?", WARM_ROWS_MAX);
        this.counts.warmRows++;
        this.counts.sqliteRows += 2;
      },
      mirror: (changes) => {
        if (this.env.MIRROR_REFS === "0") return;
        for (const [name, hash] of changes) this.mirrorPending.set(name, hash);
        if (!this.mirroring) this.ctx.waitUntil(this.mirror());
      },
    };
  }

  private async mirror(): Promise<void> {
    this.mirroring = true;
    try {
      while (this.mirrorPending.size > 0) {
        await new Promise((resolve) => setTimeout(resolve, MIRROR_INTERVAL_MS));
        const batch = [...this.mirrorPending];
        this.mirrorPending.clear();
        await Promise.all(batch.map(([name, hash]) => this.env.OBJECTS.put(this.repo + "/refs/" + name, hash)));
        this.counts.mirrorPuts += batch.length;
      }
    } finally {
      this.mirroring = false;
    }
  }

  async land(repo: string, target: string, seeds: Seed[], samples: [string, number][]): Promise<Landed> {
    this.counts.rpc++;
    const combiner = this.open(repo);
    combiner.sample(samples);
    const answer = await combiner.submit({ method: "POST", target, body: new Uint8Array(0) }, seeds);
    const objects: Seed[] = [];
    if (answer.status === 200 && answer.body.length >= LANDED_CHANGESET_OFFSET + HASH_BYTES) {
      const id = "changeset/" + toHex(answer.body.subarray(LANDED_CHANGESET_OFFSET, LANDED_CHANGESET_OFFSET + HASH_BYTES));
      const bytes = combiner.object(id);
      if (bytes !== undefined) objects.push({ id, bytes: own(bytes) });
    }
    return { answer, dictionary: combiner.dictionary(), objects };
  }

  async call(repo: string, method: string, target: string, body: Uint8Array): Promise<Answer> {
    this.counts.rpc++;
    const combiner = this.open(repo);
    const call = { method, target, body };
    return method === "GET" ? combiner.read(call) : combiner.submit(call);
  }

  private remember(seq: number, bytes: Uint8Array): void {
    const entries = indexPack(bytes);
    this.walPacks.set(seq, { bytes, entries });
    for (const entry of entries) this.walObjects.set(entry.id, bytes.subarray(entry.offset, entry.offset + entry.length));
    this.walBytes += bytes.length;
    this.counts.walBytesMax = Math.max(this.counts.walBytesMax, this.walBytes);
  }

  private async writePack(objects: Pending[]): Promise<void> {
    const sql = this.ctx.storage.sql;
    let chunk: Pending[] = [];
    let chunkBytes = 0;
    const chunks: Pending[][] = [];
    for (const object of objects) {
      if (chunk.length > 0 && chunkBytes + object.bytes.length > WAL_ROW_BYTES_MAX) {
        chunks.push(chunk);
        chunk = [];
        chunkBytes = 0;
      }
      chunk.push(object);
      chunkBytes += object.bytes.length + 64;
    }
    if (chunk.length > 0) chunks.push(chunk);
    while (this.walBytes > WAL_BYTES_MAX) await this.flush();
    const wasEmpty = this.walPacks.size === 0;
    for (const part of chunks) {
      const { bytes, offsets } = encodePack(part);
      if (bytes.length > WAL_ROW_BYTES_MAX) {
        await this.putPack(bytes, part.map((object, index) => ({ id: object.id, offset: offsets[index], length: object.bytes.length })));
        this.counts.directPacks++;
        continue;
      }
      const seq = sql.exec<{ seq: number }>("INSERT INTO wal (pack) VALUES (?) RETURNING seq", buffer(bytes)).one().seq;
      this.counts.walRows++;
      this.counts.sqliteRows++;
      this.remember(seq, bytes);
    }
    if (wasEmpty && this.walPacks.size > 0) void this.ctx.storage.setAlarm(Date.now() + FLUSH_ALARM_MS);
    void this.flush();
  }

  private async putPack(bytes: Uint8Array, entries: PackEntry[]): Promise<void> {
    const sql = this.ctx.storage.sql;
    const key = this.repo + "/packs/" + crypto.randomUUID();
    await this.env.OBJECTS.put(key, bytes);
    const pack = sql.exec<{ seq: number }>("INSERT INTO packs (key) VALUES (?) RETURNING seq", key).one().seq;
    this.counts.sqliteRows += 1 + entries.length;
    for (const entry of entries) sql.exec("INSERT OR IGNORE INTO objects (id, pack, offset, length) VALUES (?, ?, ?, ?)", entry.id, pack, entry.offset, entry.length);
  }

  private flush(): Promise<void> {
    this.flushing ??= this.flushLoop().finally(() => {
      this.flushing = null;
    });
    return this.flushing;
  }

  private async flushLoop(): Promise<void> {
    const delay = Number(this.env.FLUSH_DELAY_MS ?? 0);
    while (this.walPacks.size > 0) {
      if (delay > 0) await new Promise((resolve) => setTimeout(resolve, delay));
      const taken: [number, WalPack][] = [];
      let bytes = 0;
      for (const entry of this.walPacks) {
        if (taken.length > 0 && bytes + entry[1].bytes.length > FLUSH_BYTES_MAX) break;
        taken.push(entry);
        bytes += entry[1].bytes.length;
      }
      const entries: PackEntry[] = [];
      let base = 0;
      for (const [, pack] of taken) {
        for (const entry of pack.entries) entries.push({ id: entry.id, offset: base + entry.offset, length: entry.length });
        base += pack.bytes.length;
      }
      const started = Date.now();
      try {
        await this.putPack(concat(taken.map(([, pack]) => pack.bytes)), entries);
      } catch (error) {
        this.counts.flushFailures++;
        console.error("pack flush failed, retrying: " + String(error));
        await new Promise((resolve) => setTimeout(resolve, FLUSH_RETRY_MS));
        continue;
      }
      const last = taken[taken.length - 1][0];
      this.ctx.storage.sql.exec("DELETE FROM wal WHERE seq <= ?", last);
      this.counts.sqliteRows += taken.length;
      for (const [seq, pack] of taken) {
        this.walPacks.delete(seq);
        this.walBytes -= pack.bytes.length;
        for (const entry of pack.entries) {
          const held = this.walObjects.get(entry.id);
          if (held !== undefined && held.buffer === pack.bytes.buffer) this.walObjects.delete(entry.id);
        }
      }
      this.counts.flushes++;
      this.counts.flushMs += Date.now() - started;
    }
  }

  async alarm(): Promise<void> {
    if (this.walPacks.size === 0) return;
    await this.flush();
    if (this.walPacks.size > 0) await this.ctx.storage.setAlarm(Date.now() + FLUSH_ALARM_MS);
  }

  private async readIndexed(wanted: string[]): Promise<[string, Uint8Array][]> {
    const sql = this.ctx.storage.sql;
    const packs = new Map<number, { id: string; offset: number; length: number }[]>();
    const walFound: [string, Uint8Array][] = [];
    const ids: string[] = [];
    for (const id of wanted) {
      const held = this.walObjects.get(id);
      if (held === undefined) ids.push(id);
      else {
        walFound.push([id, held]);
        this.counts.walHits++;
      }
    }
    for (const id of ids) {
      const row = sql.exec<{ pack: number; offset: number; length: number }>("SELECT pack, offset, length FROM objects WHERE id = ?", id).toArray()[0];
      if (row === undefined) continue;
      this.counts.indexHits++;
      const entries = packs.get(row.pack) ?? [];
      entries.push({ id, offset: row.offset, length: row.length });
      packs.set(row.pack, entries);
    }
    const found: [string, Uint8Array][] = walFound;
    const started = Date.now();
    await Promise.all(
      [...packs].map(async ([pack, entries]) => {
        const key = sql.exec<{ key: string }>("SELECT key FROM packs WHERE seq = ?", pack).one().key;
        const low = Math.min(...entries.map((entry) => entry.offset));
        const high = Math.max(...entries.map((entry) => entry.offset + entry.length));
        const object = await this.env.OBJECTS.get(key, { range: { offset: low, length: high - low } });
        this.counts.packReads++;
        if (object === null) throw new Error("indexed pack " + key + " is missing");
        const bytes = new Uint8Array(await object.arrayBuffer());
        for (const entry of entries) found.push([entry.id, bytes.slice(entry.offset - low, entry.offset - low + entry.length)]);
      }),
    );
    this.counts.packReadMs += Date.now() - started;
    return found;
  }

  async objects(repo: string, ids: string[]): Promise<[string, Uint8Array][]> {
    this.counts.rpc++;
    this.counts.lookasides++;
    const combiner = this.open(repo);
    const found: [string, Uint8Array][] = [];
    const rest: string[] = [];
    for (const id of ids) {
      const bytes = combiner.object(id);
      if (bytes !== undefined) found.push([id, bytes]);
      else rest.push(id);
    }
    if (rest.length > 0) found.push(...(await this.readIndexed(rest)));
    return found.map(([id, bytes]) => [id, own(bytes)]);
  }

  async dictionary(repo: string): Promise<Uint8Array | null> {
    this.counts.rpc++;
    return this.open(repo).dictionary();
  }

  async stats(repo: string): Promise<string> {
    const combiner = this.open(repo);
    const lines = Object.entries(this.counts).map(([key, value]) => "repo_" + key + " " + value);
    return combiner.stats() + lines.join("\n") + "\n" + (this.live?.stats() ?? "");
  }

  async fetch(request: Request): Promise<Response> {
    const routed = route(new URL(request.url).pathname);
    if (routed === null || routed.path !== LIVE_PATH) return new Response("no route", { status: 404 });
    this.open(routed.repo);
    return this.live!.accept(request);
  }

  webSocketMessage(): void {}

  webSocketClose(socket: WebSocket, code: number): void {
    try {
      socket.close(code === 1005 ? 1000 : code, "closed");
    } catch {}
  }

  webSocketError(): void {}
}
