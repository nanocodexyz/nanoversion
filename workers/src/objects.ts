export const FETCH_PARALLEL_MAX = 64;
export const PUT_PARALLEL_MAX = 64;
export const SMALL_OBJECT_BYTES_MAX = 1024;
export const SMALL_POOL_QUARTERS = 3;
export const ENTRY_OVERHEAD_BYTES = 192;
export const COMPACT_SLACK_BYTES = 4096;

function entryCost(id: string, bytes: Uint8Array): number {
  return bytes.length + id.length * 2 + ENTRY_OVERHEAD_BYTES;
}

function compact(bytes: Uint8Array): Uint8Array {
  if (bytes.buffer.byteLength <= bytes.length + COMPACT_SLACK_BYTES) return bytes;
  return bytes.slice();
}

class Pool {
  private entries = new Map<string, Uint8Array>();
  private bytes = 0;
  constructor(readonly bytesMax: number) {
    if (!(bytesMax > 0)) throw new Error("cache pool bytes max must be positive");
  }
  get(id: string): Uint8Array | undefined {
    const found = this.entries.get(id);
    if (found === undefined) return undefined;
    this.entries.delete(id);
    this.entries.set(id, found);
    return found;
  }
  set(id: string, bytes: Uint8Array): void {
    const cost = entryCost(id, bytes);
    if (cost > this.bytesMax || this.entries.has(id)) return;
    this.entries.set(id, compact(bytes));
    this.bytes += cost;
    for (const [oldest, evicted] of this.entries) {
      if (this.bytes <= this.bytesMax) break;
      this.entries.delete(oldest);
      this.bytes -= entryCost(oldest, evicted);
    }
  }
  has(id: string): boolean {
    return this.entries.has(id);
  }
  get size(): number {
    return this.entries.size;
  }
  get bytesHeld(): number {
    return this.bytes;
  }
}

export interface CacheView {
  get(id: string): Uint8Array | undefined;
  set(id: string, bytes: Uint8Array): void;
}

export interface SharedCache extends CacheView {
  readonly size: number;
  readonly bytesHeld: number;
  readonly hits: number;
  readonly misses: number;
}

export class ObjectCache implements SharedCache {
  private small: Pool;
  private large: Pool;
  hits = 0;
  misses = 0;
  constructor(readonly bytesMax: number) {
    const smallBytesMax = Math.floor((bytesMax * SMALL_POOL_QUARTERS) / 4);
    this.small = new Pool(smallBytesMax);
    this.large = new Pool(bytesMax - smallBytesMax);
  }
  get(id: string): Uint8Array | undefined {
    const found = this.small.get(id) ?? this.large.get(id);
    if (found === undefined) this.misses++;
    else this.hits++;
    return found;
  }
  set(id: string, bytes: Uint8Array): void {
    if (this.small.has(id) || this.large.has(id)) return;
    (bytes.length <= SMALL_OBJECT_BYTES_MAX ? this.small : this.large).set(id, bytes);
  }
  scoped(prefix: string): CacheView {
    return { get: (id) => this.get(prefix + id), set: (id, bytes) => this.set(prefix + id, bytes) };
  }
  shared(prefix: string): SharedCache {
    const cache = this;
    let hits = 0;
    let misses = 0;
    return {
      get: (id) => {
        const found = cache.get(prefix + id);
        if (found === undefined) misses++;
        else hits++;
        return found;
      },
      set: (id, bytes) => cache.set(prefix + id, bytes),
      get size() {
        return cache.size;
      },
      get bytesHeld() {
        return cache.bytesHeld;
      },
      get hits() {
        return hits;
      },
      get misses() {
        return misses;
      },
    };
  }
  get size(): number {
    return this.small.size + this.large.size;
  }
  get bytesHeld(): number {
    return this.small.bytesHeld + this.large.bytesHeld;
  }
}

export interface Pending {
  id: string;
  bytes: Uint8Array;
}

export interface Counters {
  storeReads: number;
  storeReadMs: number;
  lookasides: number;
  stepMs: number;
  steps: number;
  rounds: number;
  chased: number;
  fetched: number;
  fetchedBytes: number;
  put: number;
  putBytes: number;
  putMs: number;
}

export function counters(): Counters {
  return { storeReads: 0, storeReadMs: 0, lookasides: 0, stepMs: 0, steps: 0, rounds: 0, chased: 0, fetched: 0, fetchedBytes: 0, put: 0, putBytes: 0, putMs: 0 };
}

export async function parallel<T>(items: T[], workersMax: number, work: (item: T) => Promise<void>): Promise<void> {
  let next = 0;
  const worker = async (): Promise<void> => {
    while (next < items.length) await work(items[next++]);
  };
  await Promise.all(Array.from({ length: Math.min(workersMax, items.length) }, worker));
}
