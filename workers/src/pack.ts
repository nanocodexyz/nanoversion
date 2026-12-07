import { toHex } from "./codec";
import { type Pending } from "./objects";

export const RECORD_MAGIC = 0x6e767331;
export const RECORD_HEADER_BYTES = 4 + 4 + 2 + 32;
export const RECORD_TRAILER_BYTES = 4;
const HASH_BYTES = 32;
const NAMESPACE_TAGS: Record<string, number> = { blob: 1, changeset: 2, tree: 3 };
const NAMESPACE_NAMES = ["", "blob", "changeset", "tree"];
const NAMESPACE_DERIVED_TAG = 4;

const HEX_VALUE = (() => {
  const table = new Int8Array(128).fill(-1);
  for (let index = 0; index < 10; index++) table[48 + index] = index;
  for (let index = 0; index < 6; index++) {
    table[97 + index] = 10 + index;
    table[65 + index] = 10 + index;
  }
  return table;
})();

const CRC_TABLES = (() => {
  const tables = new Uint32Array(16 * 256);
  for (let index = 0; index < 256; index++) {
    let value = index;
    for (let bit = 0; bit < 8; bit++) value = value & 1 ? 0xedb88320 ^ (value >>> 1) : value >>> 1;
    tables[index] = value >>> 0;
  }
  for (let slice = 1; slice < 16; slice++) {
    for (let index = 0; index < 256; index++) {
      const previous = tables[(slice - 1) * 256 + index];
      tables[slice * 256 + index] = ((previous >>> 8) ^ tables[previous & 0xff]) >>> 0;
    }
  }
  return tables;
})();

function crc32Range(bytes: Uint8Array, start: number, end: number): number {
  const t = CRC_TABLES;
  let crc = 0xffffffff;
  let index = start;
  const limit16 = end - 15;
  while (index < limit16) {
    const first = crc ^ (bytes[index] | (bytes[index + 1] << 8) | (bytes[index + 2] << 16) | (bytes[index + 3] << 24));
    const second = bytes[index + 4] | (bytes[index + 5] << 8) | (bytes[index + 6] << 16) | (bytes[index + 7] << 24);
    const third = bytes[index + 8] | (bytes[index + 9] << 8) | (bytes[index + 10] << 16) | (bytes[index + 11] << 24);
    const fourth = bytes[index + 12] | (bytes[index + 13] << 8) | (bytes[index + 14] << 16) | (bytes[index + 15] << 24);
    crc =
      t[3840 + (first & 0xff)] ^
      t[3584 + ((first >>> 8) & 0xff)] ^
      t[3328 + ((first >>> 16) & 0xff)] ^
      t[3072 + (first >>> 24)] ^
      t[2816 + (second & 0xff)] ^
      t[2560 + ((second >>> 8) & 0xff)] ^
      t[2304 + ((second >>> 16) & 0xff)] ^
      t[2048 + (second >>> 24)] ^
      t[1792 + (third & 0xff)] ^
      t[1536 + ((third >>> 8) & 0xff)] ^
      t[1280 + ((third >>> 16) & 0xff)] ^
      t[1024 + (third >>> 24)] ^
      t[768 + (fourth & 0xff)] ^
      t[512 + ((fourth >>> 8) & 0xff)] ^
      t[256 + ((fourth >>> 16) & 0xff)] ^
      t[fourth >>> 24];
    index += 16;
  }
  const limit8 = end - 7;
  while (index < limit8) {
    const low = crc ^ (bytes[index] | (bytes[index + 1] << 8) | (bytes[index + 2] << 16) | (bytes[index + 3] << 24));
    const high = bytes[index + 4] | (bytes[index + 5] << 8) | (bytes[index + 6] << 16) | (bytes[index + 7] << 24);
    crc =
      t[1792 + (low & 0xff)] ^
      t[1536 + ((low >>> 8) & 0xff)] ^
      t[1280 + ((low >>> 16) & 0xff)] ^
      t[1024 + (low >>> 24)] ^
      t[768 + (high & 0xff)] ^
      t[512 + ((high >>> 8) & 0xff)] ^
      t[256 + ((high >>> 16) & 0xff)] ^
      t[high >>> 24];
    index += 8;
  }
  while (index < end) crc = t[(crc ^ bytes[index++]) & 0xff] ^ (crc >>> 8);
  return (crc ^ 0xffffffff) >>> 0;
}

export function crc32(bytes: Uint8Array): number {
  return crc32Range(bytes, 0, bytes.length);
}

function writeHexInto(id: string, hexStart: number, out: Uint8Array, offset: number): void {
  for (let index = 0; index < HASH_BYTES; index++) {
    const high = HEX_VALUE[id.charCodeAt(hexStart + index * 2)];
    const low = HEX_VALUE[id.charCodeAt(hexStart + index * 2 + 1)];
    out[offset + index] = (high << 4) | low;
  }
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

function tag(id: string, slash: number): number {
  switch (id.charCodeAt(0)) {
    case 98:
      if (slash === 4) return 1;
      break;
    case 99:
      if (slash === 9) return 2;
      break;
    case 116:
      if (slash === 4) return 3;
      break;
  }
  const known = NAMESPACE_TAGS[id.slice(0, slash)];
  if (known !== undefined) return known;
  return NAMESPACE_DERIVED_TAG | (Number(id.slice(slash > 8 ? 8 : 0, slash)) << 8);
}

export function encodePack(objects: Pending[]): { bytes: Uint8Array; offsets: number[] } {
  const offsets = new Array<number>(objects.length);
  let length = 0;
  for (let index = 0; index < objects.length; index++) {
    length += RECORD_HEADER_BYTES + objects[index].bytes.length + RECORD_TRAILER_BYTES;
  }
  const out = new Uint8Array(length);
  let offset = 0;
  for (let index = 0; index < objects.length; index++) {
    const object = objects[index];
    const start = offset;
    const slash = object.id.indexOf("/");
    const packed = tag(object.id, slash);
    writeU32LE(out, offset, RECORD_MAGIC);
    writeU32LE(out, offset + 4, object.bytes.length);
    out[offset + 8] = packed & 0xff;
    out[offset + 9] = packed >>> 8;
    writeHexInto(object.id, slash + 1, out, offset + 10);
    out.set(object.bytes, offset + RECORD_HEADER_BYTES);
    offsets[index] = offset + RECORD_HEADER_BYTES;
    offset += RECORD_HEADER_BYTES + object.bytes.length;
    writeU32LE(out, offset, crc32Range(out, start, offset));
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
  const objects: PackEntry[] = [];
  let offset = 0;
  while (offset + RECORD_HEADER_BYTES + RECORD_TRAILER_BYTES <= bytes.length) {
    if (readU32LE(bytes, offset) !== RECORD_MAGIC) throw new Error("pack record magic at " + offset);
    const length = readU32LE(bytes, offset + 4);
    const end = offset + RECORD_HEADER_BYTES + length;
    if (end + RECORD_TRAILER_BYTES > bytes.length) throw new Error("pack record truncated at " + offset);
    if (crc32Range(bytes, offset, end) !== readU32LE(bytes, end)) throw new Error("pack record checksum at " + offset);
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
