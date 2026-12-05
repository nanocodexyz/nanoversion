export const BINARY_TYPE = "application/octet-stream";
const NAMESPACE_DERIVED_BASE = 256;
const NAMESPACE_DERIVED_KIND_MAX = 255;
const HASH_BYTES = 32;

export interface Need {
  namespace: string;
  hex: string;
}

export interface Answer {
  status: number;
  headers: [string, string][];
  body: Uint8Array;
}

export type Outcome = { kind: "response"; answer: Answer } | { kind: "need"; needs: Need[] };

const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: false });

export function namespaceName(code: number): string {
  if (code === 1) return "blob";
  if (code === 2) return "changeset";
  if (code === 3) return "tree";
  const kind = code - NAMESPACE_DERIVED_BASE;
  if (kind < 0 || kind > NAMESPACE_DERIVED_KIND_MAX) throw new Error("namespace code " + code);
  return "derived-" + kind;
}

export function isObjectPath(namespace: string, hex: string): boolean {
  const derived = /^derived-(\d{1,3})$/.exec(namespace);
  const known = ["blob", "changeset", "tree"].includes(namespace) || (derived !== null && Number(derived[1]) <= NAMESPACE_DERIVED_KIND_MAX && String(Number(derived[1])) === derived[1]);
  return known && /^[0-9a-f]{64}$/.test(hex);
}

const HEX_PAIRS = Array.from({ length: 256 }, (_, byte) => byte.toString(16).padStart(2, "0"));

export function toHex(bytes: Uint8Array): string {
  let out = "";
  for (let index = 0; index < bytes.length; index++) out += HEX_PAIRS[bytes[index]];
  return out;
}

export function sameBytes(left: Uint8Array | undefined | null, right: Uint8Array | undefined | null): boolean {
  if (!left || !right) return !left && !right;
  if (left.length !== right.length) return false;
  for (let index = 0; index < left.length; index++) if (left[index] !== right[index]) return false;
  return true;
}

class Writer {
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

class Reader {
  private offset = 0;
  private view: DataView;
  constructor(private source: Uint8Array) {
    this.view = new DataView(source.buffer, source.byteOffset, source.byteLength);
  }
  take(length: number): Uint8Array {
    if (this.offset + length > this.source.length) throw new Error("outcome truncated at " + this.offset);
    const out = this.source.subarray(this.offset, this.offset + length);
    this.offset += length;
    return out;
  }
  u8(): number {
    return this.take(1)[0];
  }
  u32(): number {
    const value = this.view.getUint32(this.offset, true);
    this.take(4);
    return value;
  }
  bytes(): Uint8Array {
    return this.take(this.u32());
  }
  str(): string {
    return decoder.decode(this.bytes());
  }
  finish(): void {
    if (this.offset !== this.source.length) throw new Error("outcome has trailing bytes");
  }
}

export function encodeCall(round: number, method: string, target: string, body: Uint8Array): Uint8Array {
  const writer = new Writer();
  writer.u32(round);
  writer.str(method);
  writer.str(target);
  writer.bytes(body);
  return writer.finish();
}

function readAnswer(reader: Reader): Answer {
  const status = reader.u32();
  const headers: [string, string][] = [];
  const count = reader.u32();
  for (let index = 0; index < count; index++) headers.push([reader.str(), reader.str()]);
  return { status, headers, body: reader.bytes().slice() };
}

export function decodeOutcome(bytes: Uint8Array): Outcome {
  const reader = new Reader(bytes);
  const tag = reader.u8();
  if (tag === 0) {
    const answer = readAnswer(reader);
    reader.finish();
    return { kind: "response", answer };
  }
  if (tag !== 1) throw new Error("outcome tag " + tag);
  const needs: Need[] = [];
  const count = reader.u32();
  for (let index = 0; index < count; index++) {
    const namespace = namespaceName(reader.u32());
    needs.push({ namespace, hex: toHex(reader.take(HASH_BYTES)) });
  }
  reader.finish();
  return { kind: "need", needs };
}

export function encodeRefs(refs: [string, Uint8Array][]): Uint8Array {
  const writer = new Writer();
  writer.u32(refs.length);
  for (const [name, hash] of refs) {
    writer.str(name);
    writer.push(hash);
  }
  return writer.finish();
}

export function decodeText(bytes: Uint8Array): string {
  return decoder.decode(bytes);
}

export function encodeCalls(calls: { method: string; target: string; body: Uint8Array }[]): Uint8Array {
  const writer = new Writer();
  writer.u32(calls.length);
  for (const call of calls) {
    writer.str(call.method);
    writer.str(call.target);
    writer.bytes(call.body);
  }
  return writer.finish();
}

export function decodeAnswers(bytes: Uint8Array): Answer[] {
  const reader = new Reader(bytes);
  const answers: Answer[] = [];
  const count = reader.u32();
  for (let index = 0; index < count; index++) answers.push(readAnswer(reader));
  reader.finish();
  return answers;
}

export const FRAME_MAGIC = 0xf7;

export function rawFrame(bytes: Uint8Array): Uint8Array {
  const header = [FRAME_MAGIC, 0];
  let length = bytes.length;
  while (length >= 0x80) {
    header.push((length & 0x7f) | 0x80);
    length = Math.floor(length / 0x80);
  }
  header.push(length);
  const out = new Uint8Array(header.length + bytes.length);
  out.set(header, 0);
  out.set(bytes, header.length);
  return out;
}
