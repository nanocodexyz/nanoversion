import { randomBytes } from "node:crypto";
import http from "node:http";
import http2 from "node:http2";
import net from "node:net";
import { performance } from "node:perf_hooks";
import tls from "node:tls";
import { Worker, isMainThread, parentPort, workerData } from "node:worker_threads";

const HASH_BYTES = 32;
const FRAMES_WANTS_MAX = 4096;
const WS_FRAMES_TAG = 0xffffffff;
const WS_FRAME_HEADER_BYTES = 10;
const TREE_VERSION = 1;
const DIRECTORY_TAG = 0;
const FNV_OFFSET = 0x811c9dc5;
const FNV_PRIME = 0x01000193;
const WRITES_BATCH_MAX = 256;
const H2_SESSIONS_DEFAULT = 24;
const BATCH_FLUSH_WAIT_MS = 2;
const DRIVER_WORKERS_MAX = 64;
const DO_MEMORY_GB = 128 / 1024;
const WS_HANDSHAKE_TIMEOUT_MS = 30_000;
const WS_CLOSE_LINGER_MS = 1000;
const WS_COALESCE_WRITES_MAX = 64;
const WS_COALESCE_BYTES_MAX = 512 * 1024;
const WS_WRITE_HEADER_BYTES = 8;
const PROGRESS_INTERVAL_MS = 5000;
const FAILED_STATUS = 0;
const R2_CLASS_A_ACTIONS = new Set([
  "ListBuckets",
  "PutBucket",
  "ListObjects",
  "PutObject",
  "CopyObject",
  "CompleteMultipartUpload",
  "CreateMultipartUpload",
  "ListMultipartUploads",
  "UploadPart",
  "UploadPartCopy",
  "ListParts",
  "PutBucketEncryption",
  "PutBucketCors",
  "PutBucketLifecycleConfiguration",
  "PutObjectAcl",
]);
const H2_FORBIDDEN_HEADERS = new Set(["connection", "keep-alive", "proxy-connection", "transfer-encoding", "upgrade", "host"]);
const encoder = new TextEncoder();
const decoder = new TextDecoder();

type Transport = "http" | "ws" | "batch";

interface Options {
  url: string;
  agents: number;
  lands: number;
  seedFiles: number;
  ref: string;
  checkouts: number;
  checkoutParallel: number;
  checkoutMode: string;
  headers: Record<string, string>;
  script: string;
  settleMs: number;
  refs: number;
  transport: Transport;
  batchSize: number;
  sessions: number;
  wsConns: number;
  wsCoalesce: boolean;
  workers: number;
  writeTimeoutMs: number;
}

function options(): Options {
  const args = process.argv.slice(2);
  const value = (name: string, fallback: string): string => {
    const index = args.indexOf("--" + name);
    return index >= 0 && index + 1 < args.length ? args[index + 1] : fallback;
  };
  const headers: Record<string, string> = {};
  args.forEach((arg, index) => {
    if (arg !== "--header" || index + 1 >= args.length) return;
    const [name, ...rest] = args[index + 1].split(":");
    headers[name.trim().toLowerCase()] = rest.join(":").trim();
  });
  if (process.env.NV_TOKEN) headers["authorization"] = "Bearer " + process.env.NV_TOKEN;
  if (process.env.CF_ACCESS_CLIENT_ID) headers["cf-access-client-id"] = process.env.CF_ACCESS_CLIENT_ID;
  if (process.env.CF_ACCESS_CLIENT_SECRET) headers["cf-access-client-secret"] = process.env.CF_ACCESS_CLIENT_SECRET;
  const url = value("url", "http://127.0.0.1:8787").replace(/\/$/, "");
  const transportRaw = value("transport", "http");
  if (transportRaw !== "http" && transportRaw !== "ws" && transportRaw !== "batch") {
    throw new Error("transport must be http, ws, or batch");
  }
  const batchSize = Number(value("batch-size", "64"));
  if (!Number.isInteger(batchSize) || batchSize < 1 || batchSize > WRITES_BATCH_MAX) {
    throw new Error("batch-size must be an integer from 1 to " + WRITES_BATCH_MAX);
  }
  const sessions = Number(value("sessions", String(H2_SESSIONS_DEFAULT)));
  if (!Number.isInteger(sessions) || sessions < 1 || sessions > 128) {
    throw new Error("sessions must be an integer from 1 to 128");
  }
  const wsConns = Number(value("ws-conns", "0"));
  if (!Number.isInteger(wsConns) || wsConns < 0 || wsConns > 128) {
    throw new Error("ws-conns must be an integer from 0 to 128");
  }
  const workers = Number(value("workers", "1"));
  if (!Number.isInteger(workers) || workers < 1 || workers > DRIVER_WORKERS_MAX) {
    throw new Error("workers must be an integer from 1 to " + DRIVER_WORKERS_MAX);
  }
  const writeTimeoutMs = Number(value("write-timeout-ms", "120000"));
  if (!Number.isInteger(writeTimeoutMs) || writeTimeoutMs < 1) {
    throw new Error("write-timeout-ms must be a positive integer");
  }
  return {
    url,
    agents: Number(value("agents", "64")),
    lands: Number(value("lands", "20")),
    seedFiles: Number(value("seed-files", "1000")),
    ref: value("ref", "bench/" + Date.now().toString(36)),
    checkouts: Number(value("checkouts", "50")),
    checkoutParallel: Number(value("checkout-parallel", "16")),
    checkoutMode: value("checkout-mode", "frames"),
    headers,
    script: value("script", "nanoversion-edge"),
    settleMs: Number(value("settle-ms", "11000")),
    refs: Number(value("refs", "1")),
    transport: transportRaw,
    batchSize,
    sessions,
    wsConns,
    wsCoalesce: args.includes("--ws-coalesce"),
    workers,
    writeTimeoutMs,
  };
}

function laneOf(ref: string, lanes: number): number {
  let hash = FNV_OFFSET;
  for (const byte of encoder.encode(ref)) hash = Math.imul(hash ^ byte, FNV_PRIME) >>> 0;
  return hash % lanes;
}

class Bytes {
  private parts: Uint8Array[] = [];
  u8(value: number): void {
    this.parts.push(Uint8Array.of(value));
  }
  u32(value: number): void {
    const out = new Uint8Array(4);
    new DataView(out.buffer).setUint32(0, value, true);
    this.parts.push(out);
  }
  u64(value: number): void {
    const out = new Uint8Array(8);
    new DataView(out.buffer).setBigUint64(0, BigInt(value), true);
    this.parts.push(out);
  }
  str(value: string): void {
    const bytes = encoder.encode(value);
    this.u32(bytes.length);
    this.parts.push(bytes);
  }
  raw(value: Uint8Array): void {
    this.parts.push(value);
  }
  finish(): Uint8Array {
    const out = new Uint8Array(this.parts.reduce((total, part) => total + part.length, 0));
    let offset = 0;
    for (const part of this.parts) {
      out.set(part, offset);
      offset += part.length;
    }
    return out;
  }
}

function writeRequest(parent: Uint8Array | null, message: string, edits: [string, string][], ref: string): Uint8Array {
  const out = new Bytes();
  if (parent === null) out.u8(0);
  else {
    out.u8(1);
    out.raw(parent);
  }
  out.str("load");
  out.str(message);
  out.u64(Date.now());
  out.u32(edits.length);
  for (const [path, content] of edits) {
    out.str(path);
    out.u8(1);
    out.str(content);
  }
  out.u8(1);
  out.str(ref);
  return out.finish();
}

function encodeWriteBatchRequest(bodies: Uint8Array[]): Uint8Array {
  let length = 4;
  for (const body of bodies) length += 4 + body.length;
  const out = new Uint8Array(length);
  const view = new DataView(out.buffer);
  view.setUint32(0, bodies.length, true);
  let offset = 4;
  for (const body of bodies) {
    view.setUint32(offset, body.length, true);
    out.set(body, offset + 4);
    offset += 4 + body.length;
  }
  return out;
}

function decodeWriteBatchResponse(bytes: Uint8Array): { status: number; body: Uint8Array }[] {
  if (bytes.length < 4) throw new Error("write batch response truncated");
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const count = view.getUint32(0, true);
  const answers: { status: number; body: Uint8Array }[] = [];
  let offset = 4;
  for (let index = 0; index < count; index++) {
    if (offset + 6 > bytes.length) throw new Error("write batch entry truncated");
    const status = view.getUint16(offset, true);
    const length = view.getUint32(offset + 2, true);
    offset += 6;
    if (offset + length > bytes.length) throw new Error("write batch body truncated");
    answers.push({ status, body: bytes.slice(offset, offset + length) });
    offset += length;
  }
  if (offset !== bytes.length) throw new Error("write batch response has trailing bytes");
  return answers;
}

function wants(namespace: number, hashes: Uint8Array[]): Uint8Array {
  const out = new Bytes();
  out.u32(hashes.length);
  for (const hash of hashes) {
    out.u8(namespace);
    out.raw(hash);
  }
  return out.finish();
}

function hex(bytes: Uint8Array): string {
  return Buffer.from(bytes).toString("hex");
}

function lines(prefix: string, count: number): string {
  return Array.from({ length: count }, (_, line) => prefix + " line " + line + "\n").join("");
}

function percentile(sorted: number[], p: number): number {
  if (sorted.length === 0) return 0;
  return Math.round(sorted[Math.min(sorted.length - 1, Math.floor((sorted.length * p) / 100))] * 10) / 10;
}

function latency(samples: number[]): Record<string, number> {
  const sorted = [...samples].sort((left, right) => left - right);
  return { p50: percentile(sorted, 50), p90: percentile(sorted, 90), p99: percentile(sorted, 99), max: percentile(sorted, 100) };
}

function round2(value: number): number {
  return Math.round(value * 100) / 100;
}

function round4(value: number): number {
  return Math.round(value * 10_000) / 10_000;
}

const cost = { durable: 0, r2Reads: 0, r2Writes: 0, requests: 0, bytesIn: 0, bytesOut: 0 };
const cacheTiers = new Map<string, number>();
const phaseSamples = new Map<string, number[]>();
const laneSamples = new Map<number, number[]>();

function recordTiming(header: string | null, lane: string | null, elapsedMs: number): void {
  for (const part of (header ?? "").split(",")) {
    const [name, ...params] = part.trim().split(";");
    const duration = params.find((param) => param.startsWith("dur="));
    if (!name || duration === undefined) continue;
    const samples = phaseSamples.get(name) ?? [];
    samples.push(Number(duration.slice("dur=".length)));
    phaseSamples.set(name, samples);
  }
  if (lane === null) return;
  const samples = laneSamples.get(Number(lane)) ?? [];
  samples.push(elapsedMs);
  laneSamples.set(Number(lane), samples);
}

interface HttpReply {
  status: number;
  body: Uint8Array;
  timing: string | null;
  lane: string | null;
  costHeader: string | null;
  cacheTier: string | null;
}

interface H2Slot {
  session: http2.ClientHttp2Session;
  inflight: number;
  usable: boolean;
}

class HttpPool {
  private readonly parsed: URL;
  private readonly basePath: string;
  private readonly isHttps: boolean;
  private readonly h1Agent: http.Agent | null;
  private readonly h2Slots: (H2Slot | null)[];
  private rr = 0;

  constructor(private readonly opts: Options) {
    this.parsed = new URL(opts.url);
    this.basePath = this.parsed.pathname.replace(/\/$/, "");
    this.isHttps = this.parsed.protocol === "https:";
    this.h1Agent = this.isHttps
      ? null
      : new http.Agent({
          keepAlive: true,
          keepAliveMsecs: 30_000,
          maxSockets: 1024,
          maxFreeSockets: 256,
          scheduling: "fifo",
        });
    this.h2Slots = this.isHttps ? new Array<H2Slot | null>(opts.sessions).fill(null) : [];
  }

  private openH2(index: number): H2Slot {
    const session = http2.connect(this.parsed.origin, {
      peerMaxConcurrentStreams: 1000,
      maxSessionMemory: 64,
    });
    const slot: H2Slot = { session, inflight: 0, usable: true };
    const drop = (): void => {
      slot.usable = false;
      if (this.h2Slots[index] === slot) this.h2Slots[index] = null;
    };
    session.on("goaway", () => {
      slot.usable = false;
      if (this.h2Slots[index] === slot) this.h2Slots[index] = null;
    });
    session.on("close", drop);
    session.on("error", drop);
    this.h2Slots[index] = slot;
    return slot;
  }

  private pickH2(): H2Slot {
    let bestIndex = -1;
    let bestInflight = Infinity;
    const count = this.h2Slots.length;
    const start = this.rr++ % count;
    for (let step = 0; step < count; step++) {
      const index = (start + step) % count;
      const slot = this.h2Slots[index];
      if (slot === null || !slot.usable || slot.session.closed || slot.session.destroyed) {
        return this.openH2(index);
      }
      if (slot.inflight < bestInflight) {
        bestInflight = slot.inflight;
        bestIndex = index;
        if (bestInflight === 0) break;
      }
    }
    return this.h2Slots[bestIndex] ?? this.openH2(start);
  }

  private requestH2(method: string, path: string, body?: Uint8Array, attempt = 0): Promise<HttpReply> {
    const slot = this.pickH2();
    slot.inflight++;
    return new Promise((resolve, reject) => {
      const headers: http2.OutgoingHttpHeaders = {
        ":method": method,
        ":path": this.basePath + path,
      };
      for (const [name, value] of Object.entries(this.opts.headers)) {
        const lower = name.toLowerCase();
        if (!H2_FORBIDDEN_HEADERS.has(lower)) headers[lower] = value;
      }
      if (body !== undefined) {
        headers["content-type"] = "application/octet-stream";
        headers["content-length"] = body.length;
      }
      let settled = false;
      const finish = (): void => {
        if (settled) return;
        settled = true;
        slot.inflight = Math.max(0, slot.inflight - 1);
      };
      let stream: http2.ClientHttp2Stream;
      try {
        stream = slot.session.request(headers, { endStream: body === undefined });
      } catch (error) {
        finish();
        if (attempt < 2) {
          slot.usable = false;
          resolve(this.requestH2(method, path, body, attempt + 1));
          return;
        }
        reject(error);
        return;
      }
      let status = 0;
      let timing: string | null = null;
      let lane: string | null = null;
      let costHeader: string | null = null;
      let cacheTier: string | null = null;
      const chunks: Buffer[] = [];
      const headerValue = (value: string | string[] | number | undefined): string | null => {
        if (value === undefined) return null;
        return Array.isArray(value) ? value.join(", ") : String(value);
      };
      stream.on("response", (responseHeaders) => {
        status = Number(responseHeaders[":status"] ?? 0);
        timing = headerValue(responseHeaders["server-timing"]);
        lane = headerValue(responseHeaders["x-nv-lane"]);
        costHeader = headerValue(responseHeaders["x-nv-cost"]);
        cacheTier = headerValue(responseHeaders["x-nv-cache"]);
      });
      stream.on("data", (chunk: Buffer) => {
        chunks.push(chunk);
      });
      stream.on("end", () => {
        finish();
        const combined = chunks.length === 1 ? chunks[0] : Buffer.concat(chunks);
        resolve({
          status,
          body: new Uint8Array(combined.buffer, combined.byteOffset, combined.byteLength),
          timing,
          lane,
          costHeader,
          cacheTier,
        });
      });
      stream.on("error", (error) => {
        finish();
        if (attempt < 2 && (stream.rstCode === http2.constants.NGHTTP2_REFUSED_STREAM || slot.session.closed || slot.session.destroyed)) {
          resolve(this.requestH2(method, path, body, attempt + 1));
          return;
        }
        reject(error);
      });
      if (body !== undefined) {
        stream.end(Buffer.from(body.buffer, body.byteOffset, body.byteLength));
      }
    });
  }

  private requestH1(method: string, path: string, body?: Uint8Array): Promise<HttpReply> {
    return new Promise((resolve, reject) => {
      const headers: http.OutgoingHttpHeaders = { ...this.opts.headers };
      if (body !== undefined) {
        headers["content-type"] = "application/octet-stream";
        headers["content-length"] = body.length;
      }
      const req = http.request(
        {
          protocol: this.parsed.protocol,
          hostname: this.parsed.hostname,
          port: this.parsed.port ? Number(this.parsed.port) : 80,
          method,
          path: this.basePath + path,
          headers,
          agent: this.h1Agent ?? undefined,
        },
        (res) => {
          const chunks: Buffer[] = [];
          const headerValue = (value: string | string[] | undefined): string | null => {
            if (value === undefined) return null;
            return Array.isArray(value) ? value.join(", ") : value;
          };
          res.on("data", (chunk: Buffer) => chunks.push(chunk));
          res.on("end", () => {
            const combined = chunks.length === 1 ? chunks[0] : Buffer.concat(chunks);
            resolve({
              status: res.statusCode ?? 0,
              body: new Uint8Array(combined.buffer, combined.byteOffset, combined.byteLength),
              timing: headerValue(res.headers["server-timing"]),
              lane: headerValue(res.headers["x-nv-lane"]),
              costHeader: headerValue(res.headers["x-nv-cost"]),
              cacheTier: headerValue(res.headers["x-nv-cache"]),
            });
          });
          res.on("error", reject);
        },
      );
      req.on("error", reject);
      if (body !== undefined) req.end(Buffer.from(body.buffer, body.byteOffset, body.byteLength));
      else req.end();
    });
  }

  request(method: string, path: string, body?: Uint8Array): Promise<HttpReply> {
    return this.isHttps ? this.requestH2(method, path, body) : this.requestH1(method, path, body);
  }

  close(): void {
    this.h1Agent?.destroy();
    for (let index = 0; index < this.h2Slots.length; index++) {
      const slot = this.h2Slots[index];
      if (slot !== null) {
        slot.usable = false;
        slot.session.close();
        this.h2Slots[index] = null;
      }
    }
  }
}

class WsWriteClient {
  private socket: net.Socket | tls.TLSSocket;
  private nextTag = 1;
  private pending = new Map<number, { resolve: (reply: { status: number; body: Uint8Array }) => void; reject: (error: Error) => void; timer: ReturnType<typeof setTimeout> }>();
  private buf = Buffer.alloc(0);
  private offset = 0;
  private fragments: Buffer[] = [];
  private closed = false;
  private queued: { tag: number; body: Uint8Array }[] = [];
  private flushScheduled = false;
  framesSent = 0;

  private constructor(
    socket: net.Socket | tls.TLSSocket,
    trailing: Buffer,
    private readonly writeTimeoutMs: number,
    private readonly coalesce: boolean,
  ) {
    this.socket = socket;
    if (trailing.length > 0) this.buf = trailing;
    socket.on("data", (chunk: Buffer) => this.onData(chunk));
    socket.on("close", () => this.failAll(new Error("websocket closed")));
    socket.on("error", (error) => this.failAll(error));
    if (this.buf.length > 0) this.parseFrames();
  }

  private static maskPool = randomBytes(65536);
  private static maskOffset = 0;

  get isClosed(): boolean {
    return this.closed;
  }

  static async connect(opts: Options, query: string): Promise<WsWriteClient> {
    let last: unknown;
    for (let attempt = 0; attempt < 3; attempt++) {
      try {
        return await WsWriteClient.connectOnce(opts, query);
      } catch (error) {
        last = error;
        if (attempt < 2) await new Promise((resolve) => setTimeout(resolve, 50 * (attempt + 1)));
      }
    }
    throw last;
  }

  private static connectOnce(opts: Options, query: string): Promise<WsWriteClient> {
    const parsed = new URL(opts.url);
    const basePath = parsed.pathname.replace(/\/$/, "");
    const isTls = parsed.protocol === "https:";
    const port = parsed.port ? Number(parsed.port) : isTls ? 443 : 80;
    const key = randomBytes(16).toString("base64");
    return new Promise((resolve, reject) => {
      const socket = isTls
        ? tls.connect({ host: parsed.hostname, port, servername: parsed.hostname, ALPNProtocols: ["http/1.1"] })
        : net.connect({ host: parsed.hostname, port });
      socket.setNoDelay(true);
      let handshakeBuf = Buffer.alloc(0);
      let done = false;
      const timer = setTimeout(() => fail(new Error("websocket handshake timed out after " + WS_HANDSHAKE_TIMEOUT_MS + " ms")), WS_HANDSHAKE_TIMEOUT_MS);
      const fail = (error: Error): void => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        socket.destroy();
        reject(error);
      };
      const onData = (chunk: Buffer): void => {
        handshakeBuf = handshakeBuf.length === 0 ? chunk : Buffer.concat([handshakeBuf, chunk]);
        const end = handshakeBuf.indexOf("\r\n\r\n");
        if (end < 0) return;
        const head = handshakeBuf.subarray(0, end).toString("latin1");
        const statusLine = head.split("\r\n", 1)[0] ?? "";
        if (!statusLine.includes(" 101 ")) {
          fail(new Error("websocket upgrade failed: " + statusLine));
          return;
        }
        done = true;
        clearTimeout(timer);
        socket.off("data", onData);
        socket.off("error", fail);
        socket.off("close", onClose);
        const trailing = handshakeBuf.subarray(end + 4);
        resolve(new WsWriteClient(socket, trailing.length > 0 ? Buffer.from(trailing) : Buffer.alloc(0), opts.writeTimeoutMs, opts.wsCoalesce));
      };
      const onClose = (): void => fail(new Error("websocket closed during handshake"));
      socket.on("data", onData);
      socket.on("error", fail);
      socket.on("close", onClose);
      socket.on(isTls ? "secureConnect" : "connect", () => {
        const linesOut = [
          "GET " + basePath + "/v1/ws" + query + " HTTP/1.1",
          "Host: " + parsed.host,
          "Upgrade: websocket",
          "Connection: Upgrade",
          "Sec-WebSocket-Key: " + key,
          "Sec-WebSocket-Version: 13",
        ];
        for (const [name, value] of Object.entries(opts.headers)) linesOut.push(name + ": " + value);
        linesOut.push("", "");
        socket.write(linesOut.join("\r\n"));
      });
    });
  }

  sendWrite(body: Uint8Array): Promise<{ status: number; body: Uint8Array }> {
    if (this.closed) return Promise.reject(new Error("websocket closed"));
    if (this.nextTag >>> 0 === WS_FRAMES_TAG) this.nextTag = 1;
    const tag = this.nextTag >>> 0;
    this.nextTag = (this.nextTag + 1) >>> 0;
    if (this.coalesce) return this.queueWrite(tag, body);
    const payload = Buffer.allocUnsafe(4 + body.length);
    payload.writeUInt32LE(tag, 0);
    payload.set(body, 4);
    cost.bytesOut += payload.length;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        if (!this.pending.delete(tag)) return;
        reject(new Error("websocket write timed out after " + this.writeTimeoutMs + " ms"));
      }, this.writeTimeoutMs);
      this.pending.set(tag, { resolve, reject, timer });
      this.sendFrame(0x2, payload);
    });
  }

  private queueWrite(tag: number, body: Uint8Array): Promise<{ status: number; body: Uint8Array }> {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        if (!this.pending.delete(tag)) return;
        reject(new Error("websocket write timed out after " + this.writeTimeoutMs + " ms"));
      }, this.writeTimeoutMs);
      this.pending.set(tag, { resolve, reject, timer });
      this.queued.push({ tag, body });
      if (this.flushScheduled) return;
      this.flushScheduled = true;
      setImmediate(() => this.flushQueued());
    });
  }

  private flushQueued(): void {
    this.flushScheduled = false;
    const queued = this.queued;
    this.queued = [];
    if (this.closed) return;
    let start = 0;
    while (start < queued.length) {
      let end = start + 1;
      let bytes = 8 + WS_WRITE_HEADER_BYTES + queued[start].body.length;
      while (end < queued.length && end - start < WS_COALESCE_WRITES_MAX && bytes + WS_WRITE_HEADER_BYTES + queued[end].body.length <= WS_COALESCE_BYTES_MAX) {
        bytes += WS_WRITE_HEADER_BYTES + queued[end].body.length;
        end++;
      }
      let payload: Buffer;
      if (end - start === 1) {
        payload = Buffer.allocUnsafe(4 + queued[start].body.length);
        payload.writeUInt32LE(queued[start].tag, 0);
        payload.set(queued[start].body, 4);
      } else {
        payload = Buffer.allocUnsafe(bytes);
        payload.writeUInt32LE(WS_FRAMES_TAG, 0);
        payload.writeUInt32LE(end - start, 4);
        let offset = 8;
        for (let index = start; index < end; index++) {
          payload.writeUInt32LE(queued[index].tag, offset);
          payload.writeUInt32LE(queued[index].body.length, offset + 4);
          payload.set(queued[index].body, offset + WS_WRITE_HEADER_BYTES);
          offset += WS_WRITE_HEADER_BYTES + queued[index].body.length;
        }
      }
      start = end;
      cost.bytesOut += payload.length;
      this.framesSent++;
      this.sendFrame(0x2, payload);
    }
  }

  private sendFrame(opcode: number, payload: Buffer): void {
    const length = payload.length;
    const headerLen = length < 126 ? 2 : length < 65536 ? 4 : 10;
    const frame = Buffer.allocUnsafe(headerLen + 4 + length);
    frame[0] = 0x80 | opcode;
    if (length < 126) {
      frame[1] = 0x80 | length;
    } else if (length < 65536) {
      frame[1] = 0x80 | 126;
      frame.writeUInt16BE(length, 2);
    } else {
      frame[1] = 0x80 | 127;
      frame.writeBigUInt64BE(BigInt(length), 2);
    }
    if (WsWriteClient.maskOffset + 4 > WsWriteClient.maskPool.length) {
      WsWriteClient.maskPool = randomBytes(65536);
      WsWriteClient.maskOffset = 0;
    }
    const m0 = WsWriteClient.maskPool[WsWriteClient.maskOffset++];
    const m1 = WsWriteClient.maskPool[WsWriteClient.maskOffset++];
    const m2 = WsWriteClient.maskPool[WsWriteClient.maskOffset++];
    const m3 = WsWriteClient.maskPool[WsWriteClient.maskOffset++];
    frame[headerLen] = m0;
    frame[headerLen + 1] = m1;
    frame[headerLen + 2] = m2;
    frame[headerLen + 3] = m3;
    const start = headerLen + 4;
    const mask = [m0, m1, m2, m3];
    for (let index = 0; index < length; index++) frame[start + index] = payload[index] ^ mask[index & 3];
    this.socket.write(frame);
  }

  private onData(chunk: Buffer): void {
    const remaining = this.buf.length - this.offset;
    if (remaining === 0) {
      this.buf = chunk;
      this.offset = 0;
    } else if (this.offset > 0) {
      this.buf = Buffer.concat([this.buf.subarray(this.offset), chunk]);
      this.offset = 0;
    } else {
      this.buf = Buffer.concat([this.buf, chunk]);
    }
    this.parseFrames();
  }

  private parseFrames(): void {
    while (this.buf.length - this.offset >= 2) {
      const b0 = this.buf[this.offset];
      const b1 = this.buf[this.offset + 1];
      const fin = (b0 & 0x80) !== 0;
      const opcode = b0 & 0x0f;
      const masked = (b1 & 0x80) !== 0;
      let length = b1 & 0x7f;
      let pos = this.offset + 2;
      if (length === 126) {
        if (this.buf.length - pos < 2) return;
        length = this.buf.readUInt16BE(pos);
        pos += 2;
      } else if (length === 127) {
        if (this.buf.length - pos < 8) return;
        length = Number(this.buf.readBigUInt64BE(pos));
        pos += 8;
      }
      const maskLen = masked ? 4 : 0;
      if (this.buf.length - pos < maskLen + length) return;
      let payload: Buffer;
      if (masked) {
        const mask = this.buf.subarray(pos, pos + 4);
        pos += 4;
        payload = Buffer.allocUnsafe(length);
        for (let index = 0; index < length; index++) payload[index] = this.buf[pos + index] ^ mask[index & 3];
      } else {
        payload = this.buf.subarray(pos, pos + length);
      }
      this.offset = pos + length;
      if (opcode === 0x9) {
        this.sendFrame(0xa, Buffer.from(payload));
        continue;
      }
      if (opcode === 0xa) continue;
      if (opcode === 0x8) {
        const code = payload.length >= 2 ? payload.readUInt16BE(0) : 1005;
        this.close();
        this.failAll(new Error("websocket closed by server with code " + code));
        return;
      }
      if (!fin) {
        this.fragments.push(Buffer.from(payload));
        continue;
      }
      let message = payload;
      if (opcode === 0x0 && this.fragments.length > 0) {
        this.fragments.push(Buffer.from(payload));
        message = Buffer.concat(this.fragments);
        this.fragments = [];
      }
      if (message.length < 6) continue;
      cost.bytesIn += message.length;
      const tag = message.readUInt32LE(0);
      if (tag === WS_FRAMES_TAG) {
        this.answerFrames(message);
        continue;
      }
      this.answer(tag, message.readUInt16LE(4), new Uint8Array(message.subarray(6)));
    }
    if (this.offset === this.buf.length) {
      this.buf = Buffer.alloc(0);
      this.offset = 0;
    }
  }

  private answer(tag: number, status: number, body: Uint8Array): void {
    const waiter = this.pending.get(tag);
    if (waiter === undefined) return;
    this.pending.delete(tag);
    clearTimeout(waiter.timer);
    waiter.resolve({ status, body });
  }

  private answerFrames(message: Buffer): void {
    if (message.length < 8) return;
    const count = message.readUInt32LE(4);
    let offset = 8;
    for (let index = 0; index < count; index++) {
      if (message.length - offset < WS_FRAME_HEADER_BYTES) return;
      const tag = message.readUInt32LE(offset);
      const status = message.readUInt16LE(offset + 4);
      const length = message.readUInt32LE(offset + 6);
      offset += WS_FRAME_HEADER_BYTES;
      if (message.length - offset < length) return;
      this.answer(tag, status, new Uint8Array(message.subarray(offset, offset + length)));
      offset += length;
    }
  }

  private failAll(error: Error): void {
    this.closed = true;
    this.queued = [];
    for (const waiter of this.pending.values()) {
      clearTimeout(waiter.timer);
      waiter.reject(error);
    }
    this.pending.clear();
  }

  close(): void {
    if (this.closed) return;
    this.closed = true;
    try {
      this.sendFrame(0x8, Buffer.alloc(0));
    } catch {}
    this.socket.end();
    setTimeout(() => this.socket.destroy(), WS_CLOSE_LINGER_MS).unref();
  }
}

class WsSlot {
  upgrades = 0;
  private reconnecting: Promise<WsWriteClient> | null = null;

  constructor(
    private client: WsWriteClient,
    private readonly opts: Options,
    private readonly query: string,
    private readonly opened: WsWriteClient[],
  ) {}

  async sendWrite(body: Uint8Array): Promise<{ status: number; body: Uint8Array }> {
    const client = this.client.isClosed ? await this.reconnect() : this.client;
    return client.sendWrite(body);
  }

  private reconnect(): Promise<WsWriteClient> {
    this.reconnecting ??= WsWriteClient.connect(this.opts, this.query).then(
      (client) => {
        this.client = client;
        this.opened.push(client);
        this.upgrades++;
        this.reconnecting = null;
        return client;
      },
      (error: unknown) => {
        this.reconnecting = null;
        throw error;
      },
    );
    return this.reconnecting;
  }
}

interface QueuedBatchWrite {
  body: Uint8Array;
  sentMs: number;
  resolve: (reply: { status: number; body: Uint8Array; timing: string | null; lane: string | null }) => void;
  reject: (error: Error) => void;
}

class LaneWriteBatcher {
  private queues = new Map<number, QueuedBatchWrite[]>();
  private timers = new Map<number, ReturnType<typeof setTimeout>>();
  private activeAgents = new Map<number, number>();
  httpRequests = 0;

  constructor(
    private readonly pool: HttpPool,
    private readonly batchSize: number,
    activePerLane: Map<number, number>,
  ) {
    for (const [lane, count] of activePerLane) this.activeAgents.set(lane, count);
  }

  enqueue(lane: number, body: Uint8Array, sentMs: number): Promise<{ status: number; body: Uint8Array; timing: string | null; lane: string | null }> {
    return new Promise((resolve, reject) => {
      let queue = this.queues.get(lane);
      if (queue === undefined) {
        queue = [];
        this.queues.set(lane, queue);
      }
      queue.push({ body, sentMs, resolve, reject });
      const target = Math.max(1, Math.min(this.batchSize, this.activeAgents.get(lane) ?? this.batchSize));
      if (queue.length >= target) {
        this.flush(lane);
      } else if (!this.timers.has(lane)) {
        this.timers.set(
          lane,
          setTimeout(() => this.flush(lane), BATCH_FLUSH_WAIT_MS),
        );
      }
    });
  }

  agentDone(lane: number): void {
    const remaining = Math.max(0, (this.activeAgents.get(lane) ?? 0) - 1);
    this.activeAgents.set(lane, remaining);
    const queue = this.queues.get(lane);
    if (queue !== undefined && queue.length > 0 && queue.length >= remaining) {
      this.flush(lane);
    }
  }

  private flush(lane: number): void {
    const timer = this.timers.get(lane);
    if (timer !== undefined) {
      clearTimeout(timer);
      this.timers.delete(lane);
    }
    const queue = this.queues.get(lane);
    if (queue === undefined || queue.length === 0) return;
    while (queue.length > 0) {
      const taken = queue.splice(0, this.batchSize);
      this.httpRequests++;
      const payload = encodeWriteBatchRequest(taken.map((item) => item.body));
      void callPool(this.pool, "POST", "/v1/writes", payload)
        .then((response) => {
          if (response.status !== 200) {
            for (const item of taken) item.resolve({ status: response.status, body: response.body, timing: response.timing, lane: response.lane });
            return;
          }
          const decoded = decodeWriteBatchResponse(response.body);
          if (decoded.length !== taken.length) throw new Error("write batch returned " + decoded.length + " of " + taken.length);
          for (let index = 0; index < taken.length; index++) {
            taken[index].resolve({ status: decoded[index].status, body: decoded[index].body, timing: index === 0 ? response.timing : null, lane: response.lane });
          }
        })
        .catch((error: unknown) => {
          const err = error instanceof Error ? error : new Error(String(error));
          for (const item of taken) item.reject(err);
        });
    }
  }
}

function laneHistograms(before: Map<string, number>, after: Map<string, number>, lanes: number): Record<string, unknown>[] {
  const rows: Record<string, unknown>[] = [];
  for (let lane = 0; lane < lanes; lane++) {
    const delta = (name: string): number => (after.get("lane" + lane + "_" + name) ?? 0) - (before.get("lane" + lane + "_" + name) ?? 0);
    const quantiles = (phase: string): Record<string, number | string> => {
      const prefix = "land_" + phase + "_ms_le_";
      const buckets = [...after.keys()]
        .filter((name) => name.startsWith("lane" + lane + "_" + prefix))
        .map((name) => name.slice(("lane" + lane + "_" + prefix).length))
        .map((bound) => ({ bound, count: delta(prefix + bound) }))
        .sort((left, right) => (left.bound === "inf" ? Infinity : Number(left.bound)) - (right.bound === "inf" ? Infinity : Number(right.bound)));
      const total = buckets.reduce((sum, bucket) => sum + bucket.count, 0);
      const at = (p: number): number | string => {
        let seen = 0;
        for (const bucket of buckets) {
          seen += bucket.count;
          if (seen >= (total * p) / 100) return bucket.bound === "inf" ? "inf" : Number(bucket.bound);
        }
        return 0;
      };
      return { p50: at(50), p90: at(90), p99: at(99) };
    };
    const rpcs: Record<string, number> = {};
    for (const name of after.keys()) {
      const prefix = "lane" + lane + "_rpc_";
      if (name.startsWith(prefix) && delta(name.slice(("lane" + lane + "_").length)) > 0) rpcs[name.slice(prefix.length)] = delta(name.slice(("lane" + lane + "_").length));
    }
    const client = latency(laneSamples.get(lane) ?? []);
    rows.push({
      lane,
      lands: (laneSamples.get(lane) ?? []).length,
      clientMs: client,
      batches: delta("batches"),
      callsPerBatch: Number((delta("calls") / Math.max(delta("batches"), 1)).toFixed(1)),
      storeReads: delta("storeReads"),
      siblingReads: delta("siblingReads"),
      queueMsBucket: quantiles("queue"),
      durableMsBucket: quantiles("durable"),
      rpcs,
    });
  }
  return rows;
}

async function callPool(pool: HttpPool, method: string, path: string, body?: Uint8Array): Promise<{ status: number; body: Uint8Array; timing: string | null; lane: string | null }> {
  const response = await pool.request(method, path, body);
  cost.requests++;
  cost.bytesOut += body?.length ?? 0;
  cost.bytesIn += response.body.length;
  for (const part of (response.costHeader ?? "").split(",")) {
    const [name, count] = part.split("=");
    if (name === "do") cost.durable += Number(count);
    if (name === "r2-reads") cost.r2Reads += Number(count);
    if (name === "r2-writes") cost.r2Writes += Number(count);
  }
  if (response.cacheTier !== null) cacheTiers.set(response.cacheTier, (cacheTiers.get(response.cacheTier) ?? 0) + 1);
  return { status: response.status, body: response.body, timing: response.timing, lane: response.lane };
}

async function stats(pool: HttpPool): Promise<Map<string, number>> {
  const response = await callPool(pool, "GET", "/v1/stats");
  const out = new Map<string, number>();
  for (const line of decoder.decode(response.body).split("\n")) {
    const [name, value] = line.split(" ");
    if (name && value !== undefined && !Number.isNaN(Number(value))) out.set(name, Number(value));
  }
  return out;
}

function landedHead(body: Uint8Array): { head: Uint8Array; rebased: boolean } {
  const head = body.slice(HASH_BYTES + 2, HASH_BYTES + 2 + HASH_BYTES);
  const previousTag = body[HASH_BYTES + 2 + HASH_BYTES];
  const rebasedAt = HASH_BYTES + 2 + HASH_BYTES + 1 + (previousTag === 1 ? HASH_BYTES : 0);
  return { head, rebased: body[rebasedAt] === 1 };
}

interface Entry {
  directory: boolean;
  name: string;
  hash: Uint8Array;
}

function decodeTree(bytes: Uint8Array): Entry[] {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  if (bytes[0] !== TREE_VERSION) throw new Error("tree version " + bytes[0]);
  const count = view.getUint32(1, true);
  const entries: Entry[] = [];
  let offset = 5;
  for (let index = 0; index < count; index++) {
    const tag = bytes[offset++];
    const length = view.getUint32(offset, true);
    const name = decoder.decode(bytes.subarray(offset + 4, offset + 4 + length));
    offset += 4 + length;
    entries.push({ directory: tag === DIRECTORY_TAG, name, hash: bytes.slice(offset, offset + HASH_BYTES) });
    offset += HASH_BYTES + 8;
  }
  return entries;
}

function decodeObjects(bytes: Uint8Array): (Uint8Array | null)[] {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const count = view.getUint32(0, true);
  const out: (Uint8Array | null)[] = [];
  let offset = 4;
  for (let index = 0; index < count; index++) {
    if (bytes[offset++] === 0) {
      out.push(null);
      continue;
    }
    const length = view.getUint32(offset, true);
    out.push(bytes.subarray(offset + 4, offset + 4 + length));
    offset += 4 + length;
  }
  return out;
}

function decodePack(bytes: Uint8Array): Map<string, Uint8Array> {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const count = view.getUint32(0, true);
  const out = new Map<string, Uint8Array>();
  let offset = 4;
  for (let index = 0; index < count; index++) {
    const tag = bytes[offset];
    const id = (tag === 3 ? "tree/" : "blob/") + hex(bytes.subarray(offset + 1, offset + 1 + HASH_BYTES));
    const length = view.getUint32(offset + 1 + HASH_BYTES, true);
    out.set(id, bytes.subarray(offset + 5 + HASH_BYTES, offset + 5 + HASH_BYTES + length));
    offset += 5 + HASH_BYTES + length;
  }
  if (offset !== bytes.length) throw new Error("pack has trailing bytes");
  return out;
}

async function checkoutPacks(pool: HttpPool, head: Uint8Array): Promise<{ files: number; bytes: number }> {
  const first = await callPool(pool, "GET", "/v1/pack/changeset/" + hex(head));
  if (first.status !== 200) throw new Error("pack " + first.status);
  const held = decodePack(first.body);
  const [rootId] = held.keys();
  if (rootId === undefined || !rootId.startsWith("tree/")) throw new Error("pack does not start with the root tree");
  let level = [rootId.slice("tree/".length)];
  let files = 0;
  let bytes = 0;
  while (level.length > 0) {
    const absent = level.filter((tree) => !held.has("tree/" + tree));
    const fetched = await Promise.all(absent.map((tree) => callPool(pool, "GET", "/v1/pack/tree/" + tree)));
    for (const got of fetched) {
      if (got.status !== 200) throw new Error("pack " + got.status);
      for (const [id, value] of decodePack(got.body)) held.set(id, value);
    }
    const next: string[] = [];
    const blobs: string[] = [];
    for (const tree of level) {
      for (const entry of decodeTree(held.get("tree/" + tree)!)) {
        if (entry.directory) next.push(hex(entry.hash));
        else blobs.push(hex(entry.hash));
      }
    }
    const missing = blobs.filter((blob) => !held.has("blob/" + blob));
    for (const got of await Promise.all(missing.map((blob) => callPool(pool, "GET", "/v1/frame/blob/" + blob)))) {
      if (got.status !== 200) throw new Error("blob " + got.status);
      bytes += got.body.length;
    }
    for (const blob of blobs) bytes += held.get("blob/" + blob)?.length ?? 0;
    files += blobs.length;
    level = next;
  }
  return { files, bytes };
}

async function checkout(pool: HttpPool, opts: Options, head: Uint8Array): Promise<{ files: number; bytes: number }> {
  if (opts.checkoutMode === "pack") return checkoutPacks(pool, head);
  const root = await callPool(pool, "GET", "/v1/root-tree/" + hex(head));
  if (root.status !== 200) throw new Error("root-tree " + root.status);
  let level: Uint8Array[] = [root.body.slice(0, HASH_BYTES)];
  const blobs: Uint8Array[] = [];
  while (level.length > 0) {
    const next: Uint8Array[] = [];
    for (let cursor = 0; cursor < level.length; ) {
      const slice = level.slice(cursor, cursor + FRAMES_WANTS_MAX);
      const answered = await callPool(pool, "POST", "/v1/objects", wants(3, slice));
      if (answered.status !== 200) throw new Error("trees " + answered.status);
      const got = decodeObjects(answered.body);
      if (got.length === 0) throw new Error("empty trees response");
      for (const tree of got) {
        if (tree === null) throw new Error("tree missing");
        for (const entry of decodeTree(tree)) (entry.directory ? next : blobs).push(entry.hash);
      }
      cursor += got.length;
    }
    level = next;
  }
  let bytes = 0;
  if (opts.checkoutMode === "frames") {
    for (let start = 0; start < blobs.length; ) {
      const got = await callPool(pool, "POST", "/v1/frames", wants(1, blobs.slice(start, start + FRAMES_WANTS_MAX)));
      if (got.status !== 200) throw new Error("frames " + got.status);
      const frames = decodeObjects(got.body);
      if (frames.length === 0) throw new Error("empty frames response");
      for (const frame of frames) {
        if (frame === null) throw new Error("blob missing");
        bytes += frame.length;
      }
      start += frames.length;
    }
    return { files: blobs.length, bytes };
  }
  const frames = [...blobs];
  await Promise.all(
    Array.from({ length: 8 }, async () => {
      while (frames.length > 0) {
        const blob = frames.pop()!;
        const got = await callPool(pool, "GET", "/v1/frame/blob/" + hex(blob));
        if (got.status !== 200) throw new Error("blob " + got.status);
        bytes += got.body.length;
      }
    }),
  );
  return { files: blobs.length, bytes };
}

interface AnalyticsResponse {
  data?: {
    viewer?: {
      accounts?: {
        workers?: { sum?: { requests?: number; subrequests?: number; errors?: number; cpuTimeUs?: number }; quantiles?: { cpuTimeP50?: number; cpuTimeP99?: number } }[];
        durable?: { sum?: { requests?: number } }[];
        durableCpu?: { sum?: { cpuTime?: number; activeTime?: number; storageRowsWritten?: number; storageRowsRead?: number } }[];
        r2?: { sum?: { requests?: number }; dimensions?: { actionType?: string } }[];
      }[];
    };
  };
  errors?: { message?: string }[];
}

async function queryGraphql(token: string, query: string, variables: Record<string, string>): Promise<AnalyticsResponse> {
  const response = await fetch("https://api.cloudflare.com/client/v4/graphql", {
    method: "POST",
    headers: { authorization: "Bearer " + token, "content-type": "application/json" },
    body: JSON.stringify({ query, variables }),
  });
  return (await response.json()) as AnalyticsResponse;
}

async function analytics(opts: Options, startedIso: string, endedIso: string): Promise<AnalyticsResponse | string> {
  const token = process.env.CF_API_TOKEN;
  const account = process.env.CF_ACCOUNT_ID;
  if (!token || !account) return "set CF_API_TOKEN (Account Analytics: Read) and CF_ACCOUNT_ID for CPU time and billed operation counts";
  const buildQuery = (withCpuSum: boolean): string =>
    "query ($account: String!, $script: String!, $start: Time!, $end: Time!) {\n" +
    "  viewer { accounts(filter: { accountTag: $account }) {\n" +
    "    workers: workersInvocationsAdaptive(limit: 100, filter: { scriptName: $script, datetime_geq: $start, datetime_leq: $end }) {\n" +
    "      sum { requests subrequests errors" +
    (withCpuSum ? " cpuTimeUs" : "") +
    " } quantiles { cpuTimeP50 cpuTimeP99 }\n" +
    "    }\n" +
    "    durable: durableObjectsInvocationsAdaptiveGroups(limit: 100, filter: { datetime_geq: $start, datetime_leq: $end }) { sum { requests } }\n" +
    "    durableCpu: durableObjectsPeriodicGroups(limit: 100, filter: { datetime_geq: $start, datetime_leq: $end }) { sum { cpuTime activeTime storageRowsWritten storageRowsRead } }\n" +
    "    r2: r2OperationsAdaptiveGroups(limit: 100, filter: { datetime_geq: $start, datetime_leq: $end }) { sum { requests } dimensions { actionType } }\n" +
    "  } }\n" +
    "}";
  const variables = { account, script: opts.script, start: startedIso, end: endedIso };
  const first = await queryGraphql(token, buildQuery(true), variables);
  if (first.errors?.some((err) => (err.message ?? "").includes("cpuTimeUs"))) {
    return queryGraphql(token, buildQuery(false), variables);
  }
  return first;
}

function billedFromAnalytics(raw: AnalyticsResponse | string, ok: number): Record<string, unknown> | null {
  if (typeof raw === "string") return null;
  const account = raw.data?.viewer?.accounts?.[0];
  if (account === undefined) return null;
  let workerReqs = 0;
  let workerCpuUs = 0;
  let hasCpuSum = false;
  let workerCpuFallbackUs = 0;
  for (const row of account.workers ?? []) {
    const reqs = row.sum?.requests ?? 0;
    workerReqs += reqs;
    if (typeof row.sum?.cpuTimeUs === "number") {
      hasCpuSum = true;
      workerCpuUs += row.sum.cpuTimeUs;
    } else if (typeof row.quantiles?.cpuTimeP50 === "number") {
      workerCpuFallbackUs += reqs * row.quantiles.cpuTimeP50;
    }
  }
  if (!hasCpuSum) workerCpuUs = workerCpuFallbackUs;
  let doReqs = 0;
  for (const row of account.durable ?? []) doReqs += row.sum?.requests ?? 0;
  let doCpuUs = 0;
  let doActiveUs = 0;
  let doRowsWritten = 0;
  let doRowsRead = 0;
  for (const row of account.durableCpu ?? []) {
    doCpuUs += row.sum?.cpuTime ?? 0;
    doActiveUs += row.sum?.activeTime ?? 0;
    doRowsWritten += row.sum?.storageRowsWritten ?? 0;
    doRowsRead += row.sum?.storageRowsRead ?? 0;
  }
  let r2ClassA = 0;
  let r2ClassB = 0;
  for (const row of account.r2 ?? []) {
    const reqs = row.sum?.requests ?? 0;
    if (R2_CLASS_A_ACTIONS.has(row.dimensions?.actionType ?? "")) r2ClassA += reqs;
    else r2ClassB += reqs;
  }
  const denom = Math.max(ok, 1);
  const workerCpuMs = workerCpuUs / 1000;
  const doCpuMs = doCpuUs / 1000;
  const doActiveMs = doActiveUs / 1000;
  const doGbSec = (doActiveUs / 1_000_000) * DO_MEMORY_GB;
  const workerRequestsUsd = (workerReqs / denom) * 0.3;
  const workerCpuUsd = (workerCpuMs / denom) * 0.02;
  const durableObjectRequestsUsd = (doReqs / denom) * 0.15;
  const durableObjectDurationUsd = (doGbSec / denom) * 12.5;
  const sqliteRowsWrittenUsd = (doRowsWritten / denom) * 1.0;
  const sqliteRowsReadUsd = (doRowsRead / denom) * 0.001;
  const r2ClassAUsd = (r2ClassA / denom) * 4.5;
  const r2ClassBUsd = (r2ClassB / denom) * 0.36;
  const total =
    workerRequestsUsd +
    workerCpuUsd +
    durableObjectRequestsUsd +
    durableObjectDurationUsd +
    sqliteRowsWrittenUsd +
    sqliteRowsReadUsd +
    r2ClassAUsd +
    r2ClassBUsd;
  return {
    workerRequests: round4(workerRequestsUsd),
    workerCpu: round4(workerCpuUsd),
    durableObjectRequests: round4(durableObjectRequestsUsd),
    durableObjectDuration: round4(durableObjectDurationUsd),
    sqliteRowsWritten: round4(sqliteRowsWrittenUsd),
    sqliteRowsRead: round4(sqliteRowsReadUsd),
    r2ClassA: round4(r2ClassAUsd),
    r2ClassB: round4(r2ClassBUsd),
    total: round4(total),
    workerCpuSource: hasCpuSum ? "sum.cpuTimeUs" : "quantiles.cpuTimeP50*requests",
    raw: {
      workerRequests: workerReqs,
      workerCpuMs: round2(workerCpuMs),
      workerCpuMsPerLand: round4(workerCpuMs / denom),
      durableObjectRequests: doReqs,
      durableObjectCpuMs: round2(doCpuMs),
      durableObjectActiveMs: round2(doActiveMs),
      durableObjectGbSec: round4(doGbSec),
      sqliteRowsWritten: doRowsWritten,
      sqliteRowsRead: doRowsRead,
      r2ClassA,
      r2ClassB,
    },
  };
}

interface WritePlan {
  seedHead: number[];
  lanesCount: number;
  agentRefs: string[];
  agentLanes: number[];
}

interface Written {
  samples: number[];
  coldSamples: number[];
  steadySamples: number[];
  statuses: [number, number][];
  rebased: number;
  httpWriteRequests: number;
  wsUpgrades: number;
  wsMessages: number;
  elapsedMs: number;
  cost: typeof cost;
  phases: [string, number[]][];
  lanes: [number, number[]][];
}

function allAgents(agents: number, index: number, stride: number): number[] {
  const chosen: number[] = [];
  for (let agent = index; agent < agents; agent += stride) chosen.push(agent);
  return chosen;
}

async function writeAgents(opts: Options, pool: HttpPool, plan: WritePlan, agents: number[], ready: () => Promise<void>): Promise<Written> {
  const seedHead = Uint8Array.from(plan.seedHead);
  const { lanesCount, agentRefs, agentLanes } = plan;
  const costBefore = { ...cost };
  const wsAll: WsWriteClient[] = [];
  const agentsPerLane = new Map<number, number>();
  const refsPerLane = new Map<number, Set<string>>();
  for (const agent of agents) {
    const lane = agentLanes[agent];
    agentsPerLane.set(lane, (agentsPerLane.get(lane) ?? 0) + 1);
    let refs = refsPerLane.get(lane);
    if (refs === undefined) {
      refs = new Set<string>();
      refsPerLane.set(lane, refs);
    }
    refs.add(agentRefs[agent]);
  }
  try {
    const wsByLane = new Map<number, WsSlot[]>();
    let wsUpgrades = 0;
    let wsMessages = 0;
    if (opts.transport === "ws") {
      const seedLane = laneOf(opts.ref, lanesCount);
      const activeLanes = [...agentsPerLane.keys()];
      const connsPerLane = opts.wsConns > 0 ? opts.wsConns : activeLanes.length === 1 ? Math.max(1, Math.min(16, Math.ceil(agents.length / 64))) : 1;
      await Promise.all(
        activeLanes.map(async (lane) => {
          const laneRefs = refsPerLane.get(lane)!;
          const baseQuery = laneRefs.size === 1 ? "?ref=" + encodeURIComponent([...laneRefs][0]) : "?lane=" + lane;
          const query = seedLane !== lane ? baseQuery + "&hint=" + seedLane : baseQuery;
          const conns = await Promise.all(Array.from({ length: connsPerLane }, () => WsWriteClient.connect(opts, query)));
          wsByLane.set(
            lane,
            conns.map((conn) => new WsSlot(conn, opts, query, wsAll)),
          );
          wsAll.push(...conns);
          wsUpgrades += conns.length;
        }),
      );
      cost.requests += wsUpgrades;
      cost.durable += wsUpgrades;
    }
    const batcher = opts.transport === "batch" ? new LaneWriteBatcher(pool, opts.batchSize, agentsPerLane) : null;
    const samples: number[] = [];
    const coldSamples: number[] = [];
    const steadySamples: number[] = [];
    const statuses = new Map<number, number>();
    let rebased = 0;
    let httpWriteRequests = 0;
    let answered = 0;
    let failed = 0;
    let lastError = "";
    await ready();
    const started = performance.now();
    const attempted = agents.length * opts.lands;
    const progress = setInterval(() => {
      const seconds = Math.round((performance.now() - started) / 1000);
      process.stderr.write("load: " + seconds + "s answered " + answered + " failed " + failed + " pending " + (attempted - answered - failed) + " of " + attempted + (lastError !== "" ? " last error: " + lastError : "") + "\n");
    }, PROGRESS_INTERVAL_MS);
    progress.unref();
    await Promise.all(
      agents.map(async (agent) => {
        let base: Uint8Array = seedHead;
        const ref = agentRefs[agent];
        const lane = agentLanes[agent];
        const wsList = wsByLane.get(lane);
        const ws = wsList !== undefined ? wsList[agent % wsList.length] : null;
        try {
          for (let land = 0; land < opts.lands; land++) {
            const file = "src/d" + (agent % 50) + "/f" + (agent % opts.seedFiles) + ".txt";
            const edits: [string, string][] = [
              [file, lines(file, 20).replace(" line 3\n", " line 3 by agent " + agent + " land " + land + "\n")],
              ["agents/a" + agent + "/l" + (land % 8) + ".txt", "agent " + agent + " land " + land + "\n"],
            ];
            const payload = writeRequest(base, "a" + agent + " l" + land, edits, ref);
            const sent = performance.now();
            let answer: { status: number; body: Uint8Array; timing: string | null; lane: string | null };
            try {
              if (opts.transport === "ws") {
                wsMessages++;
                const replied = await ws!.sendWrite(payload);
                answer = { status: replied.status, body: replied.body, timing: null, lane: String(lane) };
              } else if (opts.transport === "batch") {
                answer = await batcher!.enqueue(lane, payload, sent);
              } else {
                httpWriteRequests++;
                answer = await callPool(pool, "POST", "/v1/write", payload);
              }
            } catch (error) {
              failed++;
              lastError = String(error);
              statuses.set(FAILED_STATUS, (statuses.get(FAILED_STATUS) ?? 0) + 1);
              continue;
            }
            answered++;
            const elapsedMs = performance.now() - sent;
            samples.push(elapsedMs);
            if (land === 0) coldSamples.push(elapsedMs);
            else steadySamples.push(elapsedMs);
            recordTiming(answer.timing, answer.lane, elapsedMs);
            statuses.set(answer.status, (statuses.get(answer.status) ?? 0) + 1);
            if (answer.status !== 200) continue;
            const landed = landedHead(answer.body);
            if (landed.rebased) rebased++;
            base = landed.head;
          }
        } finally {
          batcher?.agentDone(lane);
        }
      }),
    );
    const elapsedMs = performance.now() - started;
    clearInterval(progress);
    if (lastError !== "") process.stderr.write("load: " + failed + " of " + attempted + " writes failed, last error: " + lastError + "\n");
    for (const ws of wsAll) ws.close();
    for (const slots of wsByLane.values()) for (const slot of slots) wsUpgrades += slot.upgrades;
    if (opts.transport === "batch") httpWriteRequests = batcher!.httpRequests;
    if (opts.transport === "ws") httpWriteRequests = wsUpgrades;
    if (opts.transport === "ws" && opts.wsCoalesce) wsMessages = wsAll.reduce((sum, client) => sum + client.framesSent, 0);
    return {
      samples,
      coldSamples,
      steadySamples,
      statuses: [...statuses],
      rebased,
      httpWriteRequests,
      wsUpgrades,
      wsMessages,
      elapsedMs,
      cost: Object.fromEntries((Object.keys(cost) as (keyof typeof cost)[]).map((key) => [key, cost[key] - costBefore[key]])) as typeof cost,
      phases: [...phaseSamples],
      lanes: [...laneSamples],
    };
  } finally {
    for (const ws of wsAll) ws.close();
  }
}

async function writeInWorkers(opts: Options, plan: WritePlan): Promise<Written> {
  const workers = Array.from({ length: opts.workers }, (_, index) => new Worker(new URL(import.meta.url), { workerData: { opts, plan, index, stride: opts.workers } }));
  let readyCount = 0;
  let goSent = 0;
  const results = await Promise.all(
    workers.map(
      (worker) =>
        new Promise<Written>((resolve, reject) => {
          worker.on("message", (message: { kind: string; written?: Written; error?: string }) => {
            if (message.kind === "ready") {
              readyCount++;
              if (readyCount === workers.length) {
                goSent = performance.now();
                for (const each of workers) each.postMessage({ kind: "go" });
              }
            } else if (message.kind === "done") resolve(message.written!);
            else reject(new Error(message.error ?? "driver worker failed"));
          });
          worker.on("error", reject);
        }),
    ),
  );
  const elapsedMs = performance.now() - goSent;
  for (const worker of workers) {
    worker.unref();
    void worker.terminate();
  }
  const merged: Written = {
    samples: [],
    coldSamples: [],
    steadySamples: [],
    statuses: [],
    rebased: 0,
    httpWriteRequests: 0,
    wsUpgrades: 0,
    wsMessages: 0,
    elapsedMs,
    cost: { durable: 0, r2Reads: 0, r2Writes: 0, requests: 0, bytesIn: 0, bytesOut: 0 },
    phases: [],
    lanes: [],
  };
  const statuses = new Map<number, number>();
  const phases = new Map<string, number[]>();
  const lanes = new Map<number, number[]>();
  for (const result of results) {
    for (const value of result.samples) merged.samples.push(value);
    for (const value of result.coldSamples) merged.coldSamples.push(value);
    for (const value of result.steadySamples) merged.steadySamples.push(value);
    for (const [status, count] of result.statuses) statuses.set(status, (statuses.get(status) ?? 0) + count);
    for (const [name, values] of result.phases) phases.set(name, [...(phases.get(name) ?? []), ...values]);
    for (const [lane, values] of result.lanes) lanes.set(lane, [...(lanes.get(lane) ?? []), ...values]);
    merged.rebased += result.rebased;
    merged.httpWriteRequests += result.httpWriteRequests;
    merged.wsUpgrades += result.wsUpgrades;
    merged.wsMessages += result.wsMessages;
    for (const key of Object.keys(merged.cost) as (keyof typeof cost)[]) merged.cost[key] += result.cost[key];
  }
  merged.statuses = [...statuses];
  merged.phases = [...phases];
  merged.lanes = [...lanes];
  return merged;
}

async function driverMain(): Promise<void> {
  const { opts, plan, index, stride } = workerData as { opts: Options; plan: WritePlan; index: number; stride: number };
  const port = parentPort!;
  const pool = new HttpPool(opts);
  try {
    const go = new Promise<void>((resolve) => port.once("message", () => resolve()));
    const ready = async (): Promise<void> => {
      port.postMessage({ kind: "ready" });
      await go;
    };
    const written = await writeAgents(opts, pool, plan, allAgents(opts.agents, index, stride), ready);
    port.postMessage({ kind: "done", written });
  } catch (error) {
    port.postMessage({ kind: "error", error: String(error) });
  } finally {
    pool.close();
  }
}

async function main(): Promise<void> {
  const opts = options();
  const pool = new HttpPool(opts);
  try {
    const seedEdits: [string, string][] = Array.from({ length: opts.seedFiles }, (_, file) => {
      const path = "src/d" + (file % 50) + "/f" + file + ".txt";
      return [path, lines(path, 20)];
    });
    const seeded = await callPool(pool, "POST", "/v1/write", writeRequest(null, "seed", seedEdits, opts.ref));
    if (seeded.status !== 200) throw new Error("seed write answered " + seeded.status + ": " + decoder.decode(seeded.body));
    const seedHead = landedHead(seeded.body).head;
    const before = await stats(pool);
    const lanesCount = Math.max(1, before.get("repo_lanes") ?? 1);
    const agentRefs = Array.from({ length: opts.agents }, (_, agent) => (opts.refs === 1 ? opts.ref : opts.ref + "-" + (agent % opts.refs)));
    const agentLanes = agentRefs.map((ref) => laneOf(ref, lanesCount));
    const costBefore = { ...cost };
    const startedIso = new Date().toISOString();
    const plan: WritePlan = { seedHead: Array.from(seedHead), lanesCount, agentRefs, agentLanes };
    const written = opts.workers > 1 ? await writeInWorkers(opts, plan) : await writeAgents(opts, pool, plan, allAgents(opts.agents, 0, 1), async () => {});
    if (opts.workers > 1) {
      for (const [name, values] of written.phases) phaseSamples.set(name, [...(phaseSamples.get(name) ?? []), ...values]);
      for (const [lane, values] of written.lanes) laneSamples.set(lane, [...(laneSamples.get(lane) ?? []), ...values]);
      for (const key of Object.keys(cost) as (keyof typeof cost)[]) cost[key] = costBefore[key] + written.cost[key];
    }
    const { samples, coldSamples, steadySamples, rebased, wsUpgrades, wsMessages, httpWriteRequests } = written;
    const statuses = new Map<number, number>(written.statuses);
    const elapsed = written.elapsedMs;
    if (opts.settleMs > 0) await new Promise((resolve) => setTimeout(resolve, opts.settleMs));
    const after = await stats(pool);
    const landCost = { durable: cost.durable - costBefore.durable, r2Reads: cost.r2Reads - costBefore.r2Reads, r2Writes: cost.r2Writes - costBefore.r2Writes };
    const delta = (name: string): number => (after.get(name) ?? 0) - (before.get(name) ?? 0);
    const lands = opts.agents * opts.lands;
    const ok = statuses.get(200) ?? 0;
    const headRef = opts.refs === 1 ? opts.ref : opts.ref + "-0";
    const head = await callPool(pool, "GET", "/v1/ref/" + encodeURIComponent(headRef));
    const headHash = head.body.slice(1, 1 + HASH_BYTES);
    cacheTiers.clear();
    const checkoutSamples: number[] = [];
    let checkoutFiles = 0;
    let checkoutBytes = 0;
    const checkoutStarted = performance.now();
    let remaining = opts.checkouts;
    await Promise.all(
      Array.from({ length: Math.min(opts.checkoutParallel, opts.checkouts) }, async () => {
        while (remaining > 0) {
          remaining--;
          const sent = performance.now();
          const done = await checkout(pool, opts, headHash);
          checkoutSamples.push(performance.now() - sent);
          checkoutFiles += done.files;
          checkoutBytes += done.bytes;
        }
      }),
    );
    const checkoutElapsed = performance.now() - checkoutStarted;
    const endedIso = new Date().toISOString();
    const tiers = Object.fromEntries(cacheTiers);
    const served = [...cacheTiers.values()].reduce((total, count) => total + count, 0);
    const packs = delta("repo_packs");
    const sqliteRows = delta("repo_sqliteRows");
    const doBilledRequests = opts.transport === "ws" ? wsUpgrades + wsMessages / 20 : landCost.durable;
    const perMillion = (count: number, price: number): number => round4((count / Math.max(ok, 1)) * price);
    const estWorkers = perMillion(httpWriteRequests, 0.3);
    const estDo = perMillion(doBilledRequests, 0.15);
    const estR2A = perMillion(landCost.r2Writes + delta("repo_flushes") + delta("repo_directPacks") + delta("repo_mirrorPuts"), 4.5);
    const estR2B = perMillion(landCost.r2Reads + delta("repo_storeReads") + delta("repo_packReads"), 0.36);
    const estSqlite = perMillion(sqliteRows, 1.0);
    const analyticsResult = await analytics(opts, startedIso, endedIso);
    const billedUsdPerMillionLands = billedFromAnalytics(analyticsResult, ok);
    const report = {
      url: opts.url,
      transport: opts.transport,
      batchSize: opts.transport === "batch" ? opts.batchSize : undefined,
      wsConnections: opts.transport === "ws" ? wsUpgrades : undefined,
      wsCoalesce: opts.transport === "ws" && opts.wsCoalesce ? true : undefined,
      wsMessages: opts.transport === "ws" && opts.wsCoalesce ? wsMessages : undefined,
      ref: opts.ref,
      agents: opts.agents,
      refs: opts.refs,
      lands,
      landed: ok,
      statuses: Object.fromEntries(statuses),
      rebased,
      landsPerSecond: Math.round((ok * 1000) / elapsed),
      writeLatencyMs: latency(samples),
      steadyStateWriteLatencyMs: steadySamples.length > 0 ? latency(steadySamples) : latency(samples),
      coldWriteLatencyMs: latency(coldSamples),
      writePhasesMs: Object.fromEntries([...phaseSamples].sort(([left], [right]) => (left < right ? -1 : 1)).map(([name, values]) => [name, latency(values)])),
      lanes: laneHistograms(before, after, after.get("repo_lanes") ?? 1),
      durableObject: {
        batches: delta("repo_batches"),
        callsPerBatch: Number((delta("repo_calls") / Math.max(delta("repo_batches"), 1)).toFixed(1)),
        packs,
        packObjectsPerLand: Number((delta("repo_packObjects") / Math.max(ok, 1)).toFixed(1)),
        packBytesPerLand: Math.round(delta("repo_putBytes") / Math.max(ok, 1)),
        putMsPerPack: Math.round(delta("repo_putMs") / Math.max(packs, 1)),
        commitWaitMsPerBatch: Math.round(delta("repo_commitWaitMs") / Math.max(delta("repo_batches"), 1)),
        storeReadsPerLand: Number((delta("repo_storeReads") / Math.max(ok, 1)).toFixed(2)),
        failedBatches: delta("repo_failedBatches"),
        directPacks: delta("repo_directPacks"),
        flushes: delta("repo_flushes"),
        flushFailures: delta("repo_flushFailures"),
        walBytesMax: after.get("repo_walBytesMax") ?? 0,
        computeMsMax: after.get("repo_computeMsMax") ?? 0,
        note: "stats are per Durable Object (exact) plus the one isolate that answered /v1/stats (partial)",
      },
      costCountsPerLand: {
        workerRequests: Number((httpWriteRequests / Math.max(ok, 1)).toFixed(4)),
        durableObjectRequests: Number((doBilledRequests / Math.max(ok, 1)).toFixed(4)),
        r2ClassA: Number(((landCost.r2Writes + delta("repo_flushes") + delta("repo_directPacks") + delta("repo_mirrorPuts")) / Math.max(ok, 1)).toFixed(4)),
        r2ClassB: Number(((landCost.r2Reads + delta("repo_storeReads") + delta("repo_packReads")) / Math.max(ok, 1)).toFixed(4)),
        sqliteRowsWritten: Number((sqliteRows / Math.max(ok, 1)).toFixed(4)),
      },
      estimatedUsdPerMillionLands: {
        workers: estWorkers,
        durableObjectRequests: estDo,
        r2ClassA: estR2A,
        r2ClassB: estR2B,
        sqliteRows: estSqlite,
        totalExclCpuDuration: round4(estWorkers + estDo + estR2A + estR2B + estSqlite),
        note: "list prices; excludes Worker CPU and Durable Object activeTime GB-s (see billedUsdPerMillionLands when analytics configured)",
      },
      billedUsdPerMillionLands,
      checkout: {
        checkouts: opts.checkouts,
        parallel: opts.checkoutParallel,
        mode: opts.checkoutMode,
        filesEach: Math.round(checkoutFiles / Math.max(opts.checkouts, 1)),
        checkoutsPerSecond: Number(((opts.checkouts * 1000) / Math.max(checkoutElapsed, 1)).toFixed(2)),
        filesPerSecond: Math.round((checkoutFiles * 1000) / Math.max(checkoutElapsed, 1)),
        megabytesPerSecond: Number((checkoutBytes / 1e6 / Math.max(checkoutElapsed / 1000, 0.001)).toFixed(2)),
        latencyMs: latency(checkoutSamples),
        cacheTiers: tiers,
        edgeCacheHitRate: Number(((cacheTiers.get("edge") ?? 0) / Math.max(served, 1)).toFixed(4)),
        anyCacheHitRate: Number((((cacheTiers.get("edge") ?? 0) + (cacheTiers.get("isolate") ?? 0)) / Math.max(served, 1)).toFixed(4)),
      },
      totals: { requests: cost.requests, bytesSent: cost.bytesOut, bytesReceived: cost.bytesIn },
      analytics: analyticsResult,
    };
    console.log(JSON.stringify(report, null, 2));
  } finally {
    pool.close();
  }
}

if (isMainThread) await main();
else void driverMain();
