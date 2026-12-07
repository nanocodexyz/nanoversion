import { toHex } from "../codec";

const text = new TextDecoder("utf-8", { fatal: false, ignoreBOM: true });
const HASH_BYTES = 32;

export type FileKind = "file" | "exec" | "link";
export type EntryKind = FileKind | "dir";

export interface ChangeJson {
  path: string;
  op: "put" | "delete";
  kind?: FileKind;
  blob?: string;
  bytes?: number;
}

export interface ChangesetJson {
  id: string;
  parents: string[];
  author: string;
  message: string;
  time: number;
  changes: ChangeJson[];
}

export interface EntryJson {
  name: string;
  kind: EntryKind;
  hash: string;
  bytes: number;
}

export interface LandJson {
  id: string;
  previous: string | null;
  rebased: boolean;
  attempts: number;
}

export class Reader {
  private offset = 0;
  private view: DataView;
  constructor(private bytes: Uint8Array) {
    this.view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  }
  private need(count: number): void {
    if (this.offset + count > this.bytes.length) throw new Error("truncated at " + this.offset);
  }
  u8(): number {
    this.need(1);
    return this.bytes[this.offset++];
  }
  u32(): number {
    this.need(4);
    const value = this.view.getUint32(this.offset, true);
    this.offset += 4;
    return value;
  }
  u64(): number {
    this.need(8);
    const value = Number(this.view.getBigUint64(this.offset, true));
    this.offset += 8;
    return value;
  }
  hash(): string {
    this.need(HASH_BYTES);
    const value = toHex(this.bytes.subarray(this.offset, this.offset + HASH_BYTES));
    this.offset += HASH_BYTES;
    return value;
  }
  optionHash(): string | null {
    return this.u8() === 1 ? this.hash() : null;
  }
  bytesField(): Uint8Array {
    const length = this.u32();
    this.need(length);
    const value = this.bytes.subarray(this.offset, this.offset + length);
    this.offset += length;
    return value;
  }
  str(): string {
    return text.decode(this.bytesField());
  }
}

function fileKind(tag: number): FileKind {
  if (tag === 1) return "file";
  if (tag === 2) return "exec";
  if (tag === 3) return "link";
  throw new Error("kind tag " + tag);
}

function readChange(reader: Reader, tagFirst: boolean): ChangeJson {
  let tag = tagFirst ? reader.u8() : -1;
  const path = reader.str();
  if (!tagFirst) tag = reader.u8();
  if (tag === 0) return { path, op: "delete" };
  return { path, op: "put", kind: fileKind(tag), blob: reader.hash(), bytes: reader.u64() };
}

export function decodeChangeset(id: string, bytes: Uint8Array): ChangesetJson {
  const reader = new Reader(bytes);
  if (reader.u8() !== 1) throw new Error("changeset version");
  const parents: string[] = [];
  const parentCount = reader.u8();
  for (let index = 0; index < parentCount; index++) parents.push(reader.hash());
  const author = reader.str();
  const message = reader.str();
  const time = reader.u64();
  const count = reader.u32();
  const changes: ChangeJson[] = [];
  for (let index = 0; index < count; index++) changes.push(readChange(reader, true));
  return { id, parents, author, message, time, changes };
}

export function decodeTree(bytes: Uint8Array): EntryJson[] {
  const reader = new Reader(bytes);
  if (reader.u8() !== 1) throw new Error("tree version");
  const count = reader.u32();
  const entries: EntryJson[] = [];
  for (let index = 0; index < count; index++) {
    const tag = reader.u8();
    const name = reader.str();
    entries.push({ name, kind: tag === 0 ? "dir" : fileKind(tag), hash: reader.hash(), bytes: reader.u64() });
  }
  return entries;
}

export function decodeHash(bytes: Uint8Array): string {
  return new Reader(bytes).hash();
}

export function decodeOptionHash(bytes: Uint8Array): string | null {
  return new Reader(bytes).optionHash();
}

export function decodeHashes(bytes: Uint8Array): string[] {
  const reader = new Reader(bytes);
  const count = reader.u32();
  const out: string[] = [];
  for (let index = 0; index < count; index++) out.push(reader.hash());
  return out;
}

export function decodeRefs(bytes: Uint8Array): { name: string; id: string }[] {
  const reader = new Reader(bytes);
  const count = reader.u32();
  const out: { name: string; id: string }[] = [];
  for (let index = 0; index < count; index++) out.push({ name: reader.str(), id: reader.hash() });
  return out;
}

export function decodeBlame(bytes: Uint8Array): { start: number; end: number; id: string }[] {
  const reader = new Reader(bytes);
  const count = reader.u32();
  const out: { start: number; end: number; id: string }[] = [];
  for (let index = 0; index < count; index++) {
    const start = reader.u64();
    out.push({ start, end: start + reader.u64(), id: reader.hash() });
  }
  return out;
}

function readLand(reader: Reader): LandJson {
  if (reader.u8() !== 1) throw new Error("land tag");
  return { id: reader.hash(), previous: reader.optionHash(), rebased: reader.u8() === 1, attempts: reader.u32() };
}

export function decodeLand(bytes: Uint8Array): LandJson {
  return readLand(new Reader(bytes));
}

export function decodeWriteResponse(bytes: Uint8Array): LandJson | null {
  const reader = new Reader(bytes);
  reader.hash();
  return reader.u8() === 1 ? readLand(reader) : null;
}

export interface WriteSummary {
  author: string;
  message: string;
  time: number;
  files: number;
  paths: { path: string; op: string }[];
}

export function decodeWriteSummary(bytes: Uint8Array, pathsMax: number): WriteSummary {
  const reader = new Reader(bytes);
  reader.optionHash();
  const author = reader.str();
  const message = reader.str();
  const time = reader.u64();
  const files = reader.u32();
  const paths: { path: string; op: string }[] = [];
  for (let index = 0; index < files && index < pathsMax; index++) {
    const path = reader.str();
    const tag = reader.u8();
    if (tag !== 0) reader.bytesField();
    paths.push({ path, op: tag === 0 ? "delete" : "put" });
  }
  return { author, message, time, files, paths };
}

export function writeLandRef(bytes: Uint8Array): string | null {
  const reader = new Reader(bytes);
  reader.optionHash();
  reader.str();
  reader.str();
  reader.u64();
  const count = reader.u32();
  for (let index = 0; index < count; index++) {
    reader.str();
    if (reader.u8() !== 0) reader.bytesField();
  }
  return reader.u8() === 0 ? null : reader.str();
}
