export const FETCH_PARALLEL_MAX = 64;
export const PUT_PARALLEL_MAX = 64;
export const SMALL_OBJECT_BYTES_MAX = 1024;
export const SMALL_POOL_QUARTERS = 3;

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
    if (bytes.length > this.bytesMax || this.entries.has(id)) return;
    this.entries.set(id, bytes);
    this.bytes += bytes.length;
    for (const [oldest, evicted] of this.entries) {
      if (this.bytes <= this.bytesMax) break;
      this.entries.delete(oldest);
      this.bytes -= evicted.length;
    }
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

export class ObjectCache implements CacheView {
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
    (bytes.length <= SMALL_OBJECT_BYTES_MAX ? this.small : this.large).set(id, bytes);
  }
  scoped(prefix: string): CacheView {
    return { get: (id) => this.get(prefix + id), set: (id, bytes) => this.set(prefix + id, bytes) };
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
  fetched: number;
  fetchedBytes: number;
  put: number;
  putBytes: number;
  putMs: number;
}

export function counters(): Counters {
  return { storeReads: 0, storeReadMs: 0, lookasides: 0, stepMs: 0, steps: 0, rounds: 0, fetched: 0, fetchedBytes: 0, put: 0, putBytes: 0, putMs: 0 };
}

export async function parallel<T>(items: T[], workersMax: number, work: (item: T) => Promise<void>): Promise<void> {
  let next = 0;
  const worker = async (): Promise<void> => {
    while (next < items.length) await work(items[next++]);
  };
  await Promise.all(Array.from({ length: Math.min(workersMax, items.length) }, worker));
}
