import { encodeRefs } from "./codec";

export const LANES_MAX = 256;
export const LANE_NAME_SEPARATOR = "#lane-";
const FNV_OFFSET = 0x811c9dc5;
const FNV_PRIME = 0x01000193;
const HASH_BYTES = 32;
const encoder = new TextEncoder();
const decoder = new TextDecoder();

export interface Scope {
  repo: string;
  lane: number;
  lanes: number;
  hint?: number;
}

export function laneCount(configured: string | undefined): number {
  const lanes = Number(configured ?? 1);
  if (!Number.isInteger(lanes) || lanes < 1 || lanes > LANES_MAX) throw new Error("LANES must be an integer from 1 to LANES_MAX");
  return lanes;
}

export function laneOf(ref: string, lanes: number): number {
  if (!(lanes >= 1 && lanes <= LANES_MAX)) throw new Error("lanes within LANES_MAX");
  let hash = FNV_OFFSET;
  for (const byte of encoder.encode(ref)) hash = Math.imul(hash ^ byte, FNV_PRIME) >>> 0;
  return hash % lanes;
}

export function laneName(repo: string, lane: number): string {
  return lane === 0 ? repo : repo + LANE_NAME_SEPARATOR + lane;
}

export function scopeOf(repo: string, lanes: number, lane: number, hint?: number): Scope {
  if (!(Number.isInteger(lane) && lane >= 0 && lane < lanes)) throw new Error("lane within lanes");
  return hint !== undefined && Number.isInteger(hint) && hint >= 0 && hint < lanes ? { repo, lane, lanes, hint } : { repo, lane, lanes };
}

export function refOfTarget(path: string): string | null {
  const [, , endpoint, ...rest] = path.split("?")[0].split("/");
  if (endpoint === "ref" && rest.length >= 1) return safeDecode(rest.join("/"));
  if (endpoint === "land" && rest.length >= 2) return safeDecode(rest.slice(0, -1).join("/"));
  return null;
}

function safeDecode(text: string): string | null {
  try {
    return decodeURIComponent(text);
  } catch {
    return null;
  }
}

export function decodeRefAnswer(bytes: Uint8Array): [string, Uint8Array][] {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const count = view.getUint32(0, true);
  const refs: [string, Uint8Array][] = [];
  let offset = 4;
  for (let index = 0; index < count; index++) {
    const length = view.getUint32(offset, true);
    const name = decoder.decode(bytes.subarray(offset + 4, offset + 4 + length));
    offset += 4 + length;
    refs.push([name, bytes.slice(offset, offset + HASH_BYTES)]);
    offset += HASH_BYTES;
  }
  if (offset !== bytes.length) throw new Error("ref list has trailing bytes");
  return refs;
}

export function mergeRefLists(lists: Uint8Array[]): Uint8Array {
  const merged = new Map<string, Uint8Array>();
  for (const list of lists) for (const [name, hash] of decodeRefAnswer(list)) merged.set(name, hash);
  return encodeRefs([...merged].sort(([left], [right]) => (left < right ? -1 : left > right ? 1 : 0)));
}

export function sumStats(texts: string[]): string {
  const totals = new Map<string, number>();
  const passthrough: string[] = [];
  for (const text of texts) {
    for (const line of text.split("\n")) {
      const [name, value, ...rest] = line.split(" ");
      if (!name || value === undefined || rest.length > 0 || Number.isNaN(Number(value))) {
        if (line !== "") passthrough.push(line);
        continue;
      }
      const prior = totals.get(name);
      const number = Number(value);
      totals.set(name, prior === undefined ? number : /max$/i.test(name) ? Math.max(prior, number) : prior + number);
    }
  }
  return concatLines([...[...totals].map(([name, value]) => name + " " + value), ...passthrough]);
}

function concatLines(lines: string[]): string {
  return lines.join("\n") + "\n";
}
