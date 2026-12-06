import { fromHex, toHex } from "./codec";
import { type Pending } from "./objects";

export const RECORD_MAGIC = 0x6e767331;
export const RECORD_HEADER_BYTES = 4 + 4 + 2 + 32;
export const RECORD_TRAILER_BYTES = 4;
const HASH_BYTES = 32;
const NAMESPACE_TAGS: Record<string, number> = { blob: 1, changeset: 2, tree: 3 };
const NAMESPACE_NAMES = ["", "blob", "changeset", "tree"];
const NAMESPACE_DERIVED_TAG = 4;

const CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let index = 0; index < 256; index++) {
    let value = index;
    for (let bit = 0; bit < 8; bit++) value = value & 1 ? 0xedb88320 ^ (value >>> 1) : value >>> 1;
    table[index] = value >>> 0;
  }
  return table;
})();

export function crc32(bytes: Uint8Array): number {
  let crc = 0xffffffff;
  for (let index = 0; index < bytes.length; index++) crc = CRC_TABLE[(crc ^ bytes[index]) & 0xff] ^ (crc >>> 8);
  return (crc ^ 0xffffffff) >>> 0;
}

function tag(id: string): [number, number] {
  const [namespace] = id.split("/");
  const known = NAMESPACE_TAGS[namespace];
  if (known !== undefined) return [known, 0];
  return [NAMESPACE_DERIVED_TAG, Number(namespace.slice("derived-".length))];
}

export function encodePack(objects: Pending[]): { bytes: Uint8Array; offsets: number[] } {
  const offsets: number[] = [];
  const length = objects.reduce((total, object) => total + RECORD_HEADER_BYTES + object.bytes.length + RECORD_TRAILER_BYTES, 0);
  const out = new Uint8Array(length);
  const view = new DataView(out.buffer);
  let offset = 0;
  for (const object of objects) {
    const start = offset;
    const [first, second] = tag(object.id);
    view.setUint32(offset, RECORD_MAGIC, true);
    view.setUint32(offset + 4, object.bytes.length, true);
    out[offset + 8] = first;
    out[offset + 9] = second;
    out.set(fromHex(object.id.slice(object.id.indexOf("/") + 1)), offset + 10);
    out.set(object.bytes, offset + RECORD_HEADER_BYTES);
    offsets.push(offset + RECORD_HEADER_BYTES);
    offset += RECORD_HEADER_BYTES + object.bytes.length;
    view.setUint32(offset, crc32(out.subarray(start, offset)), true);
    offset += RECORD_TRAILER_BYTES;
  }
  return { bytes: out, offsets };
}

export interface PackEntry {
  id: string;
  offset: number;
  length: number;
}

export function decodePack(bytes: Uint8Array): Pending[] {
  return indexPack(bytes).map((entry) => ({ id: entry.id, bytes: bytes.slice(entry.offset, entry.offset + entry.length) }));
}

export function indexPack(bytes: Uint8Array): PackEntry[] {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const objects: PackEntry[] = [];
  let offset = 0;
  while (offset + RECORD_HEADER_BYTES + RECORD_TRAILER_BYTES <= bytes.length) {
    if (view.getUint32(offset, true) !== RECORD_MAGIC) throw new Error("pack record magic at " + offset);
    const length = view.getUint32(offset + 4, true);
    const end = offset + RECORD_HEADER_BYTES + length;
    if (end + RECORD_TRAILER_BYTES > bytes.length) throw new Error("pack record truncated at " + offset);
    if (crc32(bytes.subarray(offset, end)) !== view.getUint32(end, true)) throw new Error("pack record checksum at " + offset);
    const first = bytes[offset + 8];
    const namespace = first === NAMESPACE_DERIVED_TAG ? "derived-" + bytes[offset + 9] : NAMESPACE_NAMES[first];
    if (namespace === undefined || namespace === "") throw new Error("pack record namespace at " + offset);
    const id = namespace + "/" + toHex(bytes.subarray(offset + 10, offset + 10 + HASH_BYTES));
    objects.push({ id, offset: offset + RECORD_HEADER_BYTES, length });
    offset = end + RECORD_TRAILER_BYTES;
  }
  if (offset !== bytes.length) throw new Error("pack has trailing bytes");
  return objects;
}
