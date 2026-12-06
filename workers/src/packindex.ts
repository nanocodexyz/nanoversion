import { fromHex, toHex } from "./codec";
import { type PackEntry } from "./pack";

export const INDEX_ENTRY_BYTES = 42;
export const INDEX_RECENT_PACKS_MAX = 32;
export const INDEX_ENTRIES_MAX = 4 * 1024 * 1024;
export const INDEX_CACHED_PACKS_MAX = 64;
const HASH_BYTES = 32;
const NAMESPACE_TAGS: Record<string, number> = { blob: 1, changeset: 2, tree: 3 };
const NAMESPACE_NAMES = ["", "blob", "changeset", "tree"];
const NAMESPACE_DERIVED_TAG = 4;
const FINGERPRINT_MIX = 0x9e3779b1;

function tagOf(id: string): [number, number, string] {
  const slash = id.indexOf("/");
  const namespace = id.slice(0, slash);
  const known = NAMESPACE_TAGS[namespace];
  const hex = id.slice(slash + 1);
  if (known !== undefined) return [known, 0, hex];
  if (!namespace.startsWith("derived-")) throw new Error("object id " + id);
  return [NAMESPACE_DERIVED_TAG, Number(namespace.slice("derived-".length)), hex];
}

export function fingerprint(id: string): number {
  const [first, second, hex] = tagOf(id);
  return (parseInt(hex.slice(0, 8), 16) ^ Math.imul(first * 256 + second, FINGERPRINT_MIX)) >>> 0;
}

export interface EncodedIndex {
  fingerprints: Uint8Array;
  entries: Uint8Array;
}

export function encodeIndex(entries: PackEntry[]): EncodedIndex {
  const keyed = entries.map((entry) => ({ entry, print: fingerprint(entry.id) }));
  keyed.sort((left, right) => left.print - right.print || (left.entry.id < right.entry.id ? -1 : left.entry.id > right.entry.id ? 1 : 0));
  const fingerprints = new Uint8Array(keyed.length * 4);
  const out = new Uint8Array(keyed.length * INDEX_ENTRY_BYTES);
  const prints = new DataView(fingerprints.buffer);
  const view = new DataView(out.buffer);
  keyed.forEach(({ entry, print }, index) => {
    const [first, second, hex] = tagOf(entry.id);
    const at = index * INDEX_ENTRY_BYTES;
    prints.setUint32(index * 4, print, true);
    out[at] = first;
    out[at + 1] = second;
    out.set(fromHex(hex), at + 2);
    view.setUint32(at + 2 + HASH_BYTES, entry.offset, true);
    view.setUint32(at + 6 + HASH_BYTES, entry.length, true);
  });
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

function idAt(entries: Uint8Array, index: number): string {
  const at = index * INDEX_ENTRY_BYTES;
  const first = entries[at];
  const namespace = first === NAMESPACE_DERIVED_TAG ? "derived-" + entries[at + 1] : NAMESPACE_NAMES[first];
  return namespace + "/" + toHex(entries.subarray(at + 2, at + 2 + HASH_BYTES));
}

export function findIn(index: EncodedIndex, id: string): { offset: number; length: number } | null {
  const prints = printsOf(index.fingerprints);
  if (index.entries.length !== prints.length * INDEX_ENTRY_BYTES) throw new Error("index entries match fingerprints");
  const print = fingerprint(id);
  const view = new DataView(index.entries.buffer, index.entries.byteOffset, index.entries.byteLength);
  for (let position = lowerBound(prints, print); position < prints.length && prints[position] === print; position++) {
    if (idAt(index.entries, position) !== id) continue;
    const at = position * INDEX_ENTRY_BYTES;
    return { offset: view.getUint32(at + 2 + HASH_BYTES, true), length: view.getUint32(at + 6 + HASH_BYTES, true) };
  }
  return null;
}

interface Sorted {
  prints: Uint32Array;
  packs: Uint32Array;
}

function mergeSorted(left: Sorted, right: Sorted): Sorted {
  const total = left.prints.length + right.prints.length;
  const prints = new Uint32Array(total);
  const packs = new Uint32Array(total);
  let from = 0;
  let other = 0;
  for (let at = 0; at < total; at++) {
    const takeLeft = other >= right.prints.length || (from < left.prints.length && left.prints[from] <= right.prints[other]);
    if (takeLeft) {
      prints[at] = left.prints[from];
      packs[at] = left.packs[from++];
    } else {
      prints[at] = right.prints[other];
      packs[at] = right.packs[other++];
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
    let next = this.merged;
    for (const { pack, prints } of this.recent) next = mergeSorted(next, { prints, packs: new Uint32Array(prints.length).fill(pack) });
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
