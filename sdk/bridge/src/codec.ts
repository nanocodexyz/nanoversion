export const HASH_BYTES = 32;
export const ID_HEADER = "x-nv-id";
export const ID_SCHEME = "blake3";
export const REFUSAL_HEADER = "x-nv-refusal";
export const BINARY_TYPE = "application/octet-stream";
export const CHANGESET_VERSION = 1;
export const TREE_VERSION = 1;
export const OBJECTS_WANTS_MAX = 4096;

export type HashHex = string;
export type FileKind = "file" | "exec" | "link";
export type EntryKind = FileKind | "dir";
export type Namespace = "blob" | "changeset" | "tree" | `derived-${number}`;

export type Change =
  | { op: "put"; path: string; kind: FileKind; blob: HashHex; bytes: number }
  | { op: "delete"; path: string };

export interface Changeset {
  id: HashHex;
  parents: HashHex[];
  author: string;
  message: string;
  timeMs: number;
  changes: Change[];
}

export interface ChangesetInput {
  parents: HashHex[];
  author: string;
  message: string;
  timeMs: number;
  changes: Change[];
}

export interface TreeEntry {
  name: string;
  kind: EntryKind;
  hash: HashHex;
  bytes: number;
}

export interface LandOutcome {
  changeset: HashHex;
  previous: HashHex | null;
  rebased: boolean;
  attempts: number;
}

export interface WriteEdit {
  path: string;
  content: { kind: FileKind; bytes: Uint8Array } | null;
}

export interface WriteRequest {
  parent: HashHex | null;
  author: string;
  message: string;
  timeMs: number;
  edits: WriteEdit[];
  land: string | null;
}

export interface WriteResponse {
  changeset: HashHex;
  landed: LandOutcome | null;
}

export interface MergeRequest {
  ours: HashHex;
  theirs: HashHex;
  author: string;
  message: string;
  timeMs: number;
}

export interface RefEntry {
  name: string;
  id: HashHex;
}

export interface BlameRange {
  start: number;
  count: number;
  end: number;
  changeset: HashHex;
}

export type StoreErrorDetail =
  | { kind: "unavailable"; what: string }
  | { kind: "timeout"; what: string }
  | { kind: "corrupt"; namespace: Namespace; key: HashHex }
  | { kind: "protocol"; what: string };

export type Refusal =
  | { kind: "store"; error: StoreErrorDetail }
  | { kind: "missing"; what: string; key: HashHex }
  | { kind: "corrupt"; what: string; key: HashHex }
  | { kind: "invalid"; what: string }
  | { kind: "full"; bound: string; value: number }
  | { kind: "conflict"; paths: string[] }
  | { kind: "contended"; attempts: number }
  | { kind: "already_present"; onto: HashHex }
  | { kind: "unauthenticated"; reason: string }
  | { kind: "forbidden"; reason: string };

const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: false });
const HEX_PAIRS = Array.from({ length: 256 }, (_, byte) => byte.toString(16).padStart(2, "0"));
const HEX_RE = /^[0-9a-f]{64}$/;

export function isHashHex(value: string): boolean {
  return HEX_RE.test(value);
}

export function toHex(bytes: Uint8Array): HashHex {
  let out = "";
  for (let i = 0; i < bytes.length; i++) {
    out += HEX_PAIRS[bytes[i]!]!;
  }
  return out;
}

export function fromHex(hex: string): Uint8Array {
  if (!HEX_RE.test(hex)) {
    throw new Error(`invalid hash hex: expected 64 lowercase hex chars, got ${JSON.stringify(hex)}`);
  }
  const out = new Uint8Array(HASH_BYTES);
  for (let i = 0; i < HASH_BYTES; i++) {
    out[i] = Number.parseInt(hex.slice(i * 2, i * 2 + 2), 16);
  }
  return out;
}

export function compareUtf8Paths(left: string, right: string): number {
  const a = textEncoder.encode(left);
  const b = textEncoder.encode(right);
  const len = Math.min(a.length, b.length);
  for (let i = 0; i < len; i++) {
    const diff = a[i]! - b[i]!;
    if (diff !== 0) return diff;
  }
  return a.length - b.length;
}

export function percentEncode(text: string, keepSlash: boolean): string {
  const bytes = textEncoder.encode(text);
  let out = "";
  for (let i = 0; i < bytes.length; i++) {
    const b = bytes[i]!;
    const plain =
      (b >= 0x30 && b <= 0x39) ||
      (b >= 0x41 && b <= 0x5a) ||
      (b >= 0x61 && b <= 0x7a) ||
      b === 0x2d ||
      b === 0x2e ||
      b === 0x5f ||
      b === 0x7e ||
      (keepSlash && b === 0x2f);
    if (plain) {
      out += String.fromCharCode(b);
    } else {
      out += "%" + HEX_PAIRS[b]!.toUpperCase();
    }
  }
  return out;
}

export class WireWriter {
  private chunks: Uint8Array[] = [];
  private totalLength = 0;

  u8(value: number): void {
    this.push(Uint8Array.of(value & 0xff));
  }

  u32(value: number): void {
    if (!Number.isInteger(value) || value < 0 || value > 0xffffffff) {
      throw new Error(`u32 out of range: ${value}`);
    }
    const buf = new Uint8Array(4);
    new DataView(buf.buffer).setUint32(0, value, true);
    this.push(buf);
  }

  u64(value: number): void {
    const safe = Number.isFinite(value) && value > 0 ? Math.trunc(value) : 0;
    const buf = new Uint8Array(8);
    new DataView(buf.buffer).setBigUint64(0, BigInt(safe), true);
    this.push(buf);
  }

  hash(hex: HashHex): void {
    this.push(fromHex(hex));
  }

  optionHash(hex: HashHex | null): void {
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
    this.bytes(textEncoder.encode(value));
  }

  namespace(ns: Namespace): void {
    if (ns === "blob") {
      this.u8(1);
    } else if (ns === "changeset") {
      this.u8(2);
    } else if (ns === "tree") {
      this.u8(3);
    } else if (ns.startsWith("derived-")) {
      const kind = Number.parseInt(ns.slice("derived-".length), 10);
      if (!Number.isInteger(kind) || kind < 0 || kind > 255) {
        throw new Error(`invalid derived namespace: ${ns}`);
      }
      this.u8(4);
      this.u8(kind);
    } else {
      throw new Error(`unknown namespace: ${String(ns)}`);
    }
  }

  push(bytes: Uint8Array): void {
    this.chunks.push(bytes);
    this.totalLength += bytes.length;
  }

  finish(): Uint8Array {
    const out = new Uint8Array(this.totalLength);
    let offset = 0;
    for (const chunk of this.chunks) {
      out.set(chunk, offset);
      offset += chunk.length;
    }
    return out;
  }
}

export class WireReader {
  private offset = 0;
  private readonly view: DataView;

  constructor(private readonly source: Uint8Array) {
    this.view = new DataView(source.buffer, source.byteOffset, source.byteLength);
  }

  private need(count: number): void {
    if (count < 0 || this.offset + count > this.source.length) {
      throw new Error(`wire decode truncated at offset ${this.offset} (wanted ${count} bytes, have ${this.source.length - this.offset})`);
    }
  }

  u8(): number {
    this.need(1);
    return this.source[this.offset++]!;
  }

  u32(): number {
    this.need(4);
    const val = this.view.getUint32(this.offset, true);
    this.offset += 4;
    return val;
  }

  u64(): number {
    this.need(8);
    const val = this.view.getBigUint64(this.offset, true);
    this.offset += 8;
    return Number(val);
  }

  hash(): HashHex {
    this.need(HASH_BYTES);
    const val = toHex(this.source.subarray(this.offset, this.offset + HASH_BYTES));
    this.offset += HASH_BYTES;
    return val;
  }

  optionHash(): HashHex | null {
    const tag = this.u8();
    if (tag === 0) return null;
    if (tag === 1) return this.hash();
    throw new Error(`invalid option hash tag ${tag} at offset ${this.offset - 1}`);
  }

  bytes(): Uint8Array {
    const length = this.u32();
    this.need(length);
    const slice = this.source.slice(this.offset, this.offset + length);
    this.offset += length;
    return slice;
  }

  str(): string {
    return textDecoder.decode(this.bytes());
  }

  namespace(): Namespace {
    const tag = this.u8();
    if (tag === 1) return "blob";
    if (tag === 2) return "changeset";
    if (tag === 3) return "tree";
    if (tag === 4) return `derived-${this.u8()}`;
    throw new Error(`invalid namespace tag ${tag}`);
  }

  finish(): void {
    if (this.offset !== this.source.length) {
      throw new Error(`trailing wire bytes: ${this.source.length - this.offset}`);
    }
  }
}

export function fileKindTag(kind: FileKind): number {
  if (kind === "file") return 1;
  if (kind === "exec") return 2;
  if (kind === "link") return 3;
  throw new Error(`unknown file kind: ${String(kind)}`);
}

export function fileKindFromTag(tag: number): FileKind {
  if (tag === 1) return "file";
  if (tag === 2) return "exec";
  if (tag === 3) return "link";
  throw new Error(`unknown file kind tag: ${tag}`);
}

function writeChange(writer: WireWriter, change: Change): void {
  if (change.op === "delete") {
    writer.u8(0);
    writer.str(change.path);
  } else {
    writer.u8(fileKindTag(change.kind));
    writer.str(change.path);
    writer.hash(change.blob);
    writer.u64(change.bytes);
  }
}

function readChange(reader: WireReader): Change {
  const tag = reader.u8();
  const path = reader.str();
  if (tag === 0) {
    return { op: "delete", path };
  }
  const kind = fileKindFromTag(tag);
  const blob = reader.hash();
  const bytes = reader.u64();
  return { op: "put", path, kind, blob, bytes };
}

export function encodeChangeset(input: ChangesetInput): Uint8Array {
  if (input.parents.length > 2) {
    throw new Error(`changeset cannot have more than 2 parents (got ${input.parents.length})`);
  }
  const sortedChanges = [...input.changes].sort((a, b) => compareUtf8Paths(a.path, b.path));
  for (let i = 1; i < sortedChanges.length; i++) {
    if (sortedChanges[i - 1]!.path === sortedChanges[i]!.path) {
      throw new Error(`duplicate path in changeset: ${sortedChanges[i]!.path}`);
    }
  }
  const writer = new WireWriter();
  writer.u8(CHANGESET_VERSION);
  writer.u8(input.parents.length);
  for (const parent of input.parents) {
    writer.hash(parent);
  }
  writer.str(input.author);
  writer.str(input.message);
  writer.u64(input.timeMs);
  writer.u32(sortedChanges.length);
  for (const change of sortedChanges) {
    writeChange(writer, change);
  }
  return writer.finish();
}

export function decodeChangeset(id: HashHex, bytes: Uint8Array): Changeset {
  const reader = new WireReader(bytes);
  const version = reader.u8();
  if (version !== CHANGESET_VERSION) {
    throw new Error(`unsupported changeset version ${version}`);
  }
  const parentCount = reader.u8();
  const parents: HashHex[] = [];
  for (let i = 0; i < parentCount; i++) {
    parents.push(reader.hash());
  }
  const author = reader.str();
  const message = reader.str();
  const timeMs = reader.u64();
  const changeCount = reader.u32();
  const changes: Change[] = [];
  for (let i = 0; i < changeCount; i++) {
    changes.push(readChange(reader));
  }
  reader.finish();
  return { id, parents, author, message, timeMs, changes };
}

export function decodeTree(bytes: Uint8Array): TreeEntry[] {
  const reader = new WireReader(bytes);
  const version = reader.u8();
  if (version !== TREE_VERSION) {
    throw new Error(`unsupported tree version ${version}`);
  }
  const count = reader.u32();
  const entries: TreeEntry[] = [];
  for (let i = 0; i < count; i++) {
    const tag = reader.u8();
    const kind: EntryKind = tag === 0 ? "dir" : fileKindFromTag(tag);
    const name = reader.str();
    const hash = reader.hash();
    const entryBytes = reader.u64();
    entries.push({ name, kind, hash, bytes: entryBytes });
  }
  reader.finish();
  return entries;
}

export function decodeHash(bytes: Uint8Array): HashHex {
  const reader = new WireReader(bytes);
  const hash = reader.hash();
  reader.finish();
  return hash;
}

export function decodeOptionHash(bytes: Uint8Array): HashHex | null {
  const reader = new WireReader(bytes);
  const hash = reader.optionHash();
  reader.finish();
  return hash;
}

export function decodeBool(bytes: Uint8Array): boolean {
  if (bytes.length !== 1 || (bytes[0] !== 0 && bytes[0] !== 1)) {
    throw new Error(`invalid wire bool (length ${bytes.length})`);
  }
  return bytes[0] === 1;
}

export function decodeHashes(bytes: Uint8Array): HashHex[] {
  const reader = new WireReader(bytes);
  const count = reader.u32();
  const out: HashHex[] = [];
  for (let i = 0; i < count; i++) {
    out.push(reader.hash());
  }
  reader.finish();
  return out;
}

export function decodeRefs(bytes: Uint8Array): RefEntry[] {
  const reader = new WireReader(bytes);
  const count = reader.u32();
  const out: RefEntry[] = [];
  for (let i = 0; i < count; i++) {
    const name = reader.str();
    const id = reader.hash();
    out.push({ name, id });
  }
  reader.finish();
  return out;
}

export function decodeChanges(bytes: Uint8Array): Change[] {
  const reader = new WireReader(bytes);
  const count = reader.u32();
  const out: Change[] = [];
  for (let i = 0; i < count; i++) {
    out.push(readChange(reader));
  }
  reader.finish();
  return out;
}

export function decodeBlame(bytes: Uint8Array): BlameRange[] {
  const reader = new WireReader(bytes);
  const runCount = reader.u32();
  const out: BlameRange[] = [];
  for (let i = 0; i < runCount; i++) {
    const start = reader.u64();
    const count = reader.u64();
    const changeset = reader.hash();
    out.push({ start, count, end: start + count, changeset });
  }
  reader.finish();
  return out;
}

export function decodeFile(bytes: Uint8Array): Uint8Array | null {
  if (bytes.length === 1 && bytes[0] === 0) {
    return null;
  }
  if (bytes.length >= 1 && bytes[0] === 1) {
    return bytes.slice(1);
  }
  throw new Error(`invalid wire file response (length ${bytes.length})`);
}

function readLand(reader: WireReader): LandOutcome {
  const tag = reader.u8();
  if (tag !== 1) {
    throw new Error(`invalid land outcome tag ${tag}`);
  }
  const changeset = reader.hash();
  const previous = reader.optionHash();
  const rebased = reader.u8() === 1;
  const attempts = reader.u32();
  return { changeset, previous, rebased, attempts };
}

export function decodeLand(bytes: Uint8Array): LandOutcome {
  const reader = new WireReader(bytes);
  const outcome = readLand(reader);
  reader.finish();
  return outcome;
}

export function encodeCas(expected: HashHex | null, next: HashHex): Uint8Array {
  const writer = new WireWriter();
  writer.optionHash(expected);
  writer.hash(next);
  return writer.finish();
}

export function encodeMergeRequest(req: MergeRequest): Uint8Array {
  const writer = new WireWriter();
  writer.hash(req.ours);
  writer.hash(req.theirs);
  writer.str(req.author);
  writer.str(req.message);
  writer.u64(req.timeMs);
  return writer.finish();
}

export function encodeWriteRequest(req: WriteRequest): Uint8Array {
  const writer = new WireWriter();
  writer.optionHash(req.parent);
  writer.str(req.author);
  writer.str(req.message);
  writer.u64(req.timeMs);
  writer.u32(req.edits.length);
  for (const edit of req.edits) {
    writer.str(edit.path);
    if (edit.content === null) {
      writer.u8(0);
    } else {
      writer.u8(fileKindTag(edit.content.kind));
      writer.bytes(edit.content.bytes);
    }
  }
  if (req.land === null) {
    writer.u8(0);
  } else {
    writer.u8(1);
    writer.str(req.land);
  }
  return writer.finish();
}

export function decodeWriteResponse(bytes: Uint8Array): WriteResponse {
  const reader = new WireReader(bytes);
  const changeset = reader.hash();
  const hasLanded = reader.u8();
  const landed = hasLanded === 0 ? null : readLand(reader);
  reader.finish();
  return { changeset, landed };
}

export function encodeWants(wants: Array<{ namespace: Namespace; hash: HashHex }>): Uint8Array {
  const writer = new WireWriter();
  writer.u32(wants.length);
  for (const want of wants) {
    writer.namespace(want.namespace);
    writer.hash(want.hash);
  }
  return writer.finish();
}

export function decodeObjects(bytes: Uint8Array): Array<Uint8Array | null> {
  const reader = new WireReader(bytes);
  const count = reader.u32();
  const out: Array<Uint8Array | null> = [];
  for (let i = 0; i < count; i++) {
    const tag = reader.u8();
    if (tag === 0) {
      out.push(null);
    } else if (tag === 1) {
      out.push(reader.bytes());
    } else {
      throw new Error(`invalid object presence tag ${tag}`);
    }
  }
  reader.finish();
  return out;
}

export function decodeRefusal(bytes: Uint8Array): Refusal {
  const reader = new WireReader(bytes);
  const tag = reader.u8();
  let refusal: Refusal;
  switch (tag) {
    case 1: {
      const subTag = reader.u8();
      let error: StoreErrorDetail;
      switch (subTag) {
        case 1:
          error = { kind: "unavailable", what: reader.str() };
          break;
        case 2:
          error = { kind: "timeout", what: reader.str() };
          break;
        case 3:
          error = { kind: "corrupt", namespace: reader.namespace(), key: reader.hash() };
          break;
        case 4:
          error = { kind: "protocol", what: reader.str() };
          break;
        default:
          throw new Error(`unknown store error tag ${subTag}`);
      }
      refusal = { kind: "store", error };
      break;
    }
    case 2:
      refusal = { kind: "missing", what: reader.str(), key: reader.hash() };
      break;
    case 3:
      refusal = { kind: "corrupt", what: reader.str(), key: reader.hash() };
      break;
    case 4:
      refusal = { kind: "invalid", what: reader.str() };
      break;
    case 5:
      refusal = { kind: "full", bound: reader.str(), value: reader.u64() };
      break;
    case 6: {
      const count = reader.u32();
      const paths: string[] = [];
      for (let i = 0; i < count; i++) {
        paths.push(reader.str());
      }
      refusal = { kind: "conflict", paths };
      break;
    }
    case 7:
      refusal = { kind: "contended", attempts: reader.u32() };
      break;
    case 8:
      refusal = { kind: "already_present", onto: reader.hash() };
      break;
    case 9:
      refusal = { kind: "unauthenticated", reason: reader.str() };
      break;
    case 10:
      refusal = { kind: "forbidden", reason: reader.str() };
      break;
    default:
      throw new Error(`unknown refusal tag ${tag}`);
  }
  reader.finish();
  return refusal;
}
