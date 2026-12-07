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

export function decodeBlame(bytes: Uint8Array, maxLine = Number.POSITIVE_INFINITY): { start: number; end: number; id: string }[] {
  const reader = new Reader(bytes);
  const count = reader.u32();
  const out: { start: number; end: number; id: string }[] = [];
  for (let index = 0; index < count; index++) {
    const start = reader.u64();
    if (start >= maxLine) break;
    out.push({ start, end: Math.min(maxLine, start + reader.u64()), id: reader.hash() });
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

const encoder = new TextEncoder();

class WireWriter {
  private chunks: Uint8Array[] = [];
  private length = 0;
  u8(value: number): void {
    this.push(Uint8Array.of(value));
  }
  u32(value: number): void {
    const bytes = new Uint8Array(4);
    new DataView(bytes.buffer).setUint32(0, value, true);
    this.push(bytes);
  }
  u64(value: number): void {
    const bytes = new Uint8Array(8);
    new DataView(bytes.buffer).setBigUint64(0, BigInt(Math.max(0, Math.trunc(value))), true);
    this.push(bytes);
  }
  hash(hex: string): void {
    this.push(fromHex(hex));
  }
  optionHash(hex: string | null): void {
    if (hex === null) {
      this.u8(0);
    } else {
      this.u8(1);
      this.hash(hex);
    }
  }
  bytes(value: Uint8Array): void {
    this.u32(value.length);
    this.push(value);
  }
  str(value: string): void {
    this.bytes(encoder.encode(value));
  }
  push(bytes: Uint8Array): void {
    this.chunks.push(bytes);
    this.length += bytes.length;
  }
  finish(): Uint8Array {
    const out = new Uint8Array(this.length);
    let offset = 0;
    for (const chunk of this.chunks) {
      out.set(chunk, offset);
      offset += chunk.length;
    }
    return out;
  }
}

export function fromHex(hex: string): Uint8Array {
  if (hex.length !== HASH_BYTES * 2) throw new Error("want a 64-hex hash");
  const out = new Uint8Array(HASH_BYTES);
  for (let index = 0; index < HASH_BYTES; index++) {
    const byte = Number.parseInt(hex.slice(index * 2, index * 2 + 2), 16);
    if (Number.isNaN(byte)) throw new Error("invalid hex hash");
    out[index] = byte;
  }
  return out;
}

function kindTag(kind: FileKind): number {
  if (kind === "file") return 1;
  if (kind === "exec") return 2;
  if (kind === "link") return 3;
  throw new Error("unknown file kind " + String(kind));
}

export interface WriteEditInput {
  path: string;
  content: { kind: FileKind; bytes: Uint8Array } | null;
}

export function encodeWriteRequest(input: {
  parent: string | null;
  author: string;
  message: string;
  timeMs: number;
  edits: WriteEditInput[];
  land: string | null;
}): Uint8Array {
  const writer = new WireWriter();
  writer.optionHash(input.parent);
  writer.str(input.author);
  writer.str(input.message);
  writer.u64(input.timeMs);
  writer.u32(input.edits.length);
  for (const edit of input.edits) {
    writer.str(edit.path);
    if (edit.content === null) {
      writer.u8(0);
    } else {
      writer.u8(kindTag(edit.content.kind));
      writer.bytes(edit.content.bytes);
    }
  }
  if (input.land === null) {
    writer.u8(0);
  } else {
    writer.u8(1);
    writer.str(input.land);
  }
  return writer.finish();
}

export function decodeWriteResult(bytes: Uint8Array): { changeset: string; landed: LandJson | null } {
  const reader = new Reader(bytes);
  const changeset = reader.hash();
  const landed = reader.u8() === 1 ? readLand(reader) : null;
  return { changeset, landed };
}

export function encodeMergeRequest(input: { ours: string; theirs: string; author: string; message: string; timeMs: number }): Uint8Array {
  const writer = new WireWriter();
  writer.hash(input.ours);
  writer.hash(input.theirs);
  writer.str(input.author);
  writer.str(input.message);
  writer.u64(input.timeMs);
  return writer.finish();
}

export function encodeCas(expected: string | null, next: string): Uint8Array {
  const writer = new WireWriter();
  writer.optionHash(expected);
  writer.hash(next);
  return writer.finish();
}

export function decodeBool(bytes: Uint8Array): boolean {
  return new Reader(bytes).u8() === 1;
}
