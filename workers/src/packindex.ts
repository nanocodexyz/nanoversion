import { type PackEntry } from "./pack";

export const INDEX_ENTRY_BYTES = 42;
export const INDEX_RECENT_PACKS_MAX = 32;
export const INDEX_ENTRIES_MAX = 4 * 1024 * 1024;
export const INDEX_CACHED_PACKS_MAX = 64;
const HASH_BYTES = 32;
const NAMESPACE_DERIVED_TAG = 4;
const FINGERPRINT_MIX = 0x9e3779b1;

const HEX_VALUE = (() => {
  const table = new Int8Array(128).fill(-1);
  for (let index = 0; index < 10; index++) table[48 + index] = index;
  for (let index = 0; index < 6; index++) {
    table[97 + index] = 10 + index;
    table[65 + index] = 10 + index;
  }
  return table;
})();

function parseTag(id: string): { first: number; second: number; hexStart: number } {
  const slash = id.indexOf("/");
  if (slash === 4 && id.charCodeAt(0) === 98 && id.charCodeAt(1) === 108 && id.charCodeAt(2) === 111 && id.charCodeAt(3) === 98) {
    return { first: 1, second: 0, hexStart: 5 };
  }
  if (slash === 4 && id.charCodeAt(0) === 116 && id.charCodeAt(1) === 114 && id.charCodeAt(2) === 101 && id.charCodeAt(3) === 101) {
    return { first: 3, second: 0, hexStart: 5 };
  }
  if (slash === 9 && id.startsWith("changeset")) {
    return { first: 2, second: 0, hexStart: 10 };
  }
  if (slash > 8 && id.startsWith("derived-")) {
    let second = 0;
    for (let index = 8; index < slash; index++) {
      const digit = id.charCodeAt(index) - 48;
      if (digit < 0 || digit > 9) throw new Error("object id " + id);
      second = second * 10 + digit;
    }
    return { first: NAMESPACE_DERIVED_TAG, second, hexStart: slash + 1 };
  }
  throw new Error("object id " + id);
}

function fingerprintOf(id: string, first: number, second: number, hexStart: number): number {
  let head = 0;
  for (let index = 0; index < 8; index++) {
    const code = id.charCodeAt(hexStart + index);
    head = (head << 4) | (code < 128 ? HEX_VALUE[code] : 0);
  }
  return (head ^ Math.imul(first * 256 + second, FINGERPRINT_MIX)) >>> 0;
}

export function fingerprint(id: string): number {
  const { first, second, hexStart } = parseTag(id);
  return fingerprintOf(id, first, second, hexStart);
}

function writeU32LE(out: Uint8Array, offset: number, value: number): void {
  out[offset] = value & 0xff;
  out[offset + 1] = (value >>> 8) & 0xff;
  out[offset + 2] = (value >>> 16) & 0xff;
  out[offset + 3] = (value >>> 24) & 0xff;
}

function readU32LE(bytes: Uint8Array, offset: number): number {
  return (bytes[offset] | (bytes[offset + 1] << 8) | (bytes[offset + 2] << 16) | (bytes[offset + 3] << 24)) >>> 0;
}

export interface EncodedIndex {
  fingerprints: Uint8Array;
  entries: Uint8Array;
}

const RADIX_SMALL_COUNT = 1024;

function sortedByPrint(prints: Uint32Array, entries: PackEntry[]): Uint32Array {
  const count = prints.length;
  let from = new Uint32Array(count);
  let to = new Uint32Array(count);
  let keys = new Uint32Array(prints);
  let keysNext = new Uint32Array(count);
  for (let index = 0; index < count; index++) from[index] = index;
  const bits = count < RADIX_SMALL_COUNT ? 8 : 11;
  const passes = Math.ceil(32 / bits);
  const mask = (1 << bits) - 1;
  const buckets = new Uint32Array(1 << bits);
  for (let pass = 0; pass < passes; pass++) {
    const shift = pass * bits;
    buckets.fill(0);
    for (let index = 0; index < count; index++) buckets[(keys[index] >>> shift) & mask]++;
    let total = 0;
    for (let bucket = 0; bucket <= mask; bucket++) {
      const size = buckets[bucket];
      buckets[bucket] = total;
      total += size;
    }
    for (let index = 0; index < count; index++) {
      const key = keys[index];
      const at = buckets[(key >>> shift) & mask]++;
      keysNext[at] = key;
      to[at] = from[index];
    }
    const swap = from;
    from = to;
    to = swap;
    const swapKeys = keys;
    keys = keysNext;
    keysNext = swapKeys;
  }
  let start = 0;
  while (start < count) {
    const print = prints[from[start]];
    let end = start + 1;
    while (end < count && prints[from[end]] === print) end++;
    if (end - start > 1) {
      const run = Array.from(from.subarray(start, end));
      run.sort((left, right) => (entries[left].id < entries[right].id ? -1 : entries[left].id > entries[right].id ? 1 : 0));
      from.set(run, start);
    }
    start = end;
  }
  return from;
}

export function encodeIndex(entries: PackEntry[]): EncodedIndex {
  const count = entries.length;
  const prints = new Uint32Array(count);
  const firsts = new Uint8Array(count);
  const seconds = new Uint8Array(count);
  const starts = new Uint8Array(count);
  for (let index = 0; index < count; index++) {
    const { first, second, hexStart } = parseTag(entries[index].id);
    prints[index] = fingerprintOf(entries[index].id, first, second, hexStart);
    firsts[index] = first;
    seconds[index] = second;
    starts[index] = hexStart;
  }
  const order = sortedByPrint(prints, entries);
  const fingerprints = new Uint8Array(count * 4);
  const out = new Uint8Array(count * INDEX_ENTRY_BYTES);
  for (let index = 0; index < count; index++) {
    const item = order[index];
    const entry = entries[item];
    const hexStart = starts[item];
    const at = index * INDEX_ENTRY_BYTES;
    writeU32LE(fingerprints, index * 4, prints[item]);
    out[at] = firsts[item];
    out[at + 1] = seconds[item];
    for (let byte = 0; byte < HASH_BYTES; byte++) {
      const high = HEX_VALUE[entry.id.charCodeAt(hexStart + byte * 2)];
      const low = HEX_VALUE[entry.id.charCodeAt(hexStart + byte * 2 + 1)];
      out[at + 2 + byte] = (high << 4) | low;
    }
    writeU32LE(out, at + 2 + HASH_BYTES, entry.offset);
    writeU32LE(out, at + 6 + HASH_BYTES, entry.length);
  }
  return { fingerprints, entries: out };
}

function printsOf(bytes: Uint8Array): Uint32Array {
  if (bytes.length % 4 !== 0) throw new Error("index fingerprints are whole u32s");
  const aligned = bytes.byteOffset % 4 === 0 ? bytes : bytes.slice();
  return new Uint32Array(aligned.buffer, aligned.byteOffset, aligned.length / 4);
}

function lowerBound(prints: Uint32Array, print: number): number {
  let low = 0;
  let high = prints.length;
  while (low < high) {
    const middle = (low + high) >>> 1;
    if (prints[middle] < print) low = middle + 1;
    else high = middle;
  }
  return low;
}

function matchesEntry(entries: Uint8Array, at: number, first: number, second: number, id: string, hexStart: number): boolean {
  if (entries[at] !== first || entries[at + 1] !== second) return false;
  if (id.length - hexStart !== HASH_BYTES * 2) return false;
  for (let byte = 0; byte < HASH_BYTES; byte++) {
    const c0 = id.charCodeAt(hexStart + byte * 2);
    const c1 = id.charCodeAt(hexStart + byte * 2 + 1);
    if (c0 >= 128 || c1 >= 128) return false;
    const expected = (HEX_VALUE[c0] << 4) | HEX_VALUE[c1];
    if (entries[at + 2 + byte] !== expected) return false;
  }
  return true;
}

export function findIn(index: EncodedIndex, id: string): { offset: number; length: number } | null {
  const prints = printsOf(index.fingerprints);
  if (index.entries.length !== prints.length * INDEX_ENTRY_BYTES) throw new Error("index entries match fingerprints");
  const { first, second, hexStart } = parseTag(id);
  const print = fingerprintOf(id, first, second, hexStart);
  for (let position = lowerBound(prints, print); position < prints.length && prints[position] === print; position++) {
    const at = position * INDEX_ENTRY_BYTES;
    if (!matchesEntry(index.entries, at, first, second, id, hexStart)) continue;
    return { offset: readU32LE(index.entries, at + 2 + HASH_BYTES), length: readU32LE(index.entries, at + 6 + HASH_BYTES) };
  }
  return null;
}

interface Sorted {
  prints: Uint32Array;
  packs: Uint32Array;
}

function mergeMany(base: Sorted, recent: { pack: number; prints: Uint32Array }[]): Sorted {
  const sourcePrints: Uint32Array[] = [];
  const sourcePacks: (Uint32Array | null)[] = [];
  const sourcePackId: number[] = [];
  let total = 0;
  if (base.prints.length > 0) {
    sourcePrints.push(base.prints);
    sourcePacks.push(base.packs);
    sourcePackId.push(0);
    total += base.prints.length;
  }
  for (let index = 0; index < recent.length; index++) {
    const item = recent[index];
    if (item.prints.length === 0) continue;
    sourcePrints.push(item.prints);
    sourcePacks.push(null);
    sourcePackId.push(item.pack);
    total += item.prints.length;
  }
  const prints = new Uint32Array(total);
  const packs = new Uint32Array(total);
  const sources = sourcePrints.length;
  if (sources === 0) return { prints, packs };
  if (sources === 1) {
    prints.set(sourcePrints[0]);
    const existing = sourcePacks[0];
    if (existing !== null) packs.set(existing);
    else packs.fill(sourcePackId[0]);
    return { prints, packs };
  }
  const cursors = new Int32Array(sources);
  const heap = new Int32Array(sources);
  let heapSize = 0;
  const less = (left: number, right: number): boolean => {
    const leftPrint = sourcePrints[left][cursors[left]];
    const rightPrint = sourcePrints[right][cursors[right]];
    return leftPrint < rightPrint || (leftPrint === rightPrint && left < right);
  };
  for (let source = 0; source < sources; source++) {
    let at = heapSize++;
    heap[at] = source;
    while (at > 0) {
      const parent = (at - 1) >>> 1;
      if (!less(heap[at], heap[parent])) break;
      const swap = heap[parent];
      heap[parent] = heap[at];
      heap[at] = swap;
      at = parent;
    }
  }
  for (let out = 0; out < total; out++) {
    const top = heap[0];
    const cursor = cursors[top];
    prints[out] = sourcePrints[top][cursor];
    const topPacks = sourcePacks[top];
    packs[out] = topPacks !== null ? topPacks[cursor] : sourcePackId[top];
    const nextCursor = cursor + 1;
    if (nextCursor < sourcePrints[top].length) {
      cursors[top] = nextCursor;
    } else {
      heapSize--;
      if (heapSize === 0) break;
      heap[0] = heap[heapSize];
    }
    let at = 0;
    while (true) {
      const left = at * 2 + 1;
      if (left >= heapSize) break;
      const right = left + 1;
      const smallest = right < heapSize && less(heap[right], heap[left]) ? right : left;
      if (!less(heap[smallest], heap[at])) break;
      const swap = heap[at];
      heap[at] = heap[smallest];
      heap[smallest] = swap;
      at = smallest;
    }
  }
  return { prints, packs };
}

export class PackIndex {
  private merged: Sorted = { prints: new Uint32Array(0), packs: new Uint32Array(0) };
  private recent: { pack: number; prints: Uint32Array }[] = [];
  private entries = 0;
  oldestPack = 0;
  readonly counts = { merges: 0, droppedPacks: 0 };

  get size(): number {
    return this.entries;
  }

  add(pack: number, fingerprints: Uint8Array): void {
    if (!(Number.isInteger(pack) && pack >= 0 && pack < 2 ** 32)) throw new Error("pack sequence fits u32");
    const prints = printsOf(fingerprints);
    this.recent.push({ pack, prints });
    this.entries += prints.length;
    if (this.recent.length > INDEX_RECENT_PACKS_MAX) this.merge();
  }

  candidates(id: string): number[] {
    const print = fingerprint(id);
    const found: number[] = [];
    for (let position = this.recent.length - 1; position >= 0; position--) {
      const { pack, prints } = this.recent[position];
      const at = lowerBound(prints, print);
      if (at < prints.length && prints[at] === print) found.push(pack);
    }
    for (let at = lowerBound(this.merged.prints, print); at < this.merged.prints.length && this.merged.prints[at] === print; at++) {
      found.push(this.merged.packs[at]);
    }
    return found;
  }

  private merge(): void {
    let next = mergeMany(this.merged, this.recent);
    this.recent = [];
    this.counts.merges++;
    if (next.prints.length > INDEX_ENTRIES_MAX) next = this.drop(next);
    this.merged = next;
    this.entries = next.prints.length;
    if (this.entries > INDEX_ENTRIES_MAX) throw new Error("pack index holds at most INDEX_ENTRIES_MAX entries");
  }

  private drop(sorted: Sorted): Sorted {
    const counts = new Map<number, number>();
    for (const pack of sorted.packs) counts.set(pack, (counts.get(pack) ?? 0) + 1);
    let kept = 0;
    let oldest = Number.MAX_SAFE_INTEGER;
    for (const pack of [...counts.keys()].sort((left, right) => right - left)) {
      const count = counts.get(pack) ?? 0;
      if (kept + count > INDEX_ENTRIES_MAX) break;
      kept += count;
      oldest = pack;
    }
    const prints = new Uint32Array(kept);
    const packs = new Uint32Array(kept);
    let at = 0;
    for (let from = 0; from < sorted.prints.length; from++) {
      if (sorted.packs[from] < oldest) continue;
      prints[at] = sorted.prints[from];
      packs[at++] = sorted.packs[from];
    }
    this.counts.droppedPacks += [...counts.keys()].filter((pack) => pack < oldest).length;
    this.oldestPack = Math.max(this.oldestPack, oldest);
    return { prints, packs };
  }
}
