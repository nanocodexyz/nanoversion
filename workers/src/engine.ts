import { decodeOutcome, decodeText, encodeCall, encodeRefs, namespaceName, sameBytes, toHex, type Answer, type Outcome } from "./codec";
import { type CacheView, type Counters, type Pending } from "./objects";
import { type HostRefs } from "./refs";
import { type Held, type Lookaside } from "./steps";

const HOST_UNKNOWN = -1n;
const HOST_ABSENT = -2n;
const HOST_NO_REFS = -1;
const HASH_BYTES = 32;

export interface Context {
  repo: string;
  cache: CacheView;
  fetched: Map<string, Uint8Array>;
  absent: Set<string>;
  pending: Map<string, Pending>;
  inflight: Held | null;
  index: Lookaside | null;
  skipRecomputable?: boolean;
  fresh: { has(id: string): boolean };
  refs: HostRefs;
  counters: Counters;
}

interface Exports {
  memory: WebAssembly.Memory;
  nv_alloc(bytes: number): number;
  nv_free(pointer: number, bytes: number): void;
  nv_step(pointer: number, bytes: number): number;
  nv_unavailable(pointer: number, bytes: number): number;
  nv_reset(): void;
  nv_select(pointer: number, bytes: number): void;
  nv_authorize(pointer: number, bytes: number): number;
}

export class Engine {
  private exports: Exports;
  private context: Context | null = null;
  private staged: Uint8Array | null = null;
  private selected: string | null = null;

  constructor(module: WebAssembly.Module) {
    const instance = new WebAssembly.Instance(module, { nv: this.imports() });
    this.exports = instance.exports as unknown as Exports;
  }

  step(context: Context, round: number, method: string, target: string, body: Uint8Array): Outcome {
    if (this.context !== null) throw new Error("engine re-entered");
    this.context = context;
    try {
      context.counters.steps++;
      if (this.selected !== context.repo) {
        const name = new TextEncoder().encode(context.repo);
        const pointer = this.exports.nv_alloc(name.length);
        this.memory().set(name, pointer);
        this.exports.nv_select(pointer, name.length);
        this.exports.nv_free(pointer, name.length);
        this.selected = context.repo;
      }
      const started = performance.now();
      const outcome = decodeOutcome(this.call("nv_step", encodeCall(round, method, target, body)));
      context.counters.stepMs += performance.now() - started;
      return outcome;
    } finally {
      this.context = null;
      this.staged = null;
    }
  }

  reset(): void {
    this.exports.nv_reset();
  }

  memoryBytes(): number {
    return this.exports.memory.buffer.byteLength;
  }

  unavailable(message: string): Outcome {
    return decodeOutcome(this.call("nv_unavailable", new TextEncoder().encode(message)));
  }

  authorize(input: Uint8Array): Answer | null {
    const out = this.call("nv_authorize", input);
    if (out.length === 0) return null;
    const outcome = decodeOutcome(out);
    if (outcome.kind !== "response") throw new Error("authorize asked for objects");
    return outcome.answer;
  }

  private call(name: "nv_step" | "nv_unavailable" | "nv_authorize", input: Uint8Array): Uint8Array {
    const pointer = this.exports.nv_alloc(input.length);
    this.memory().set(input, pointer);
    const out = this.exports[name](pointer, input.length);
    this.exports.nv_free(pointer, input.length);
    const length = new DataView(this.exports.memory.buffer).getUint32(out, true);
    const bytes = this.memory().slice(out + 4, out + 4 + length);
    this.exports.nv_free(out, 4 + length);
    return bytes;
  }

  private memory(): Uint8Array {
    return new Uint8Array(this.exports.memory.buffer);
  }

  private current(): Context {
    if (this.context === null) throw new Error("host call outside a step");
    return this.context;
  }

  private id(namespace: number, key: number): string {
    return namespaceName(namespace) + "/" + toHex(this.memory().subarray(key, key + HASH_BYTES));
  }

  private text(pointer: number, length: number): string {
    return decodeText(this.memory().slice(pointer, pointer + length));
  }

  private lookup(context: Context, id: string): Uint8Array | undefined {
    return context.pending.get(id)?.bytes ?? context.fetched.get(id) ?? context.inflight?.get(id) ?? context.cache.get(id);
  }

  private imports(): WebAssembly.ModuleImports {
    return {
      object_get: (namespace: number, key: number): bigint => {
        const context = this.current();
        const id = this.id(namespace, key);
        const found = this.lookup(context, id);
        if (found !== undefined) {
          this.staged = found;
          return BigInt(found.length);
        }
        return context.absent.has(id) ? HOST_ABSENT : HOST_UNKNOWN;
      },
      object_take: (out: number): void => {
        if (this.staged === null) throw new Error("object_take without object_get");
        this.memory().set(this.staged, out);
        this.staged = null;
      },
      object_put: (namespace: number, key: number, bytes: number, length: number): number => {
        const context = this.current();
        const id = this.id(namespace, key);
        const copy = this.memory().slice(bytes, bytes + length);
        const existing = this.lookup(context, id);
        if (existing !== undefined) return sameBytes(existing, copy) ? 0 : 1;
        context.pending.set(id, { id, bytes: copy });
        context.absent.delete(id);
        return 0;
      },
      object_fresh: (namespace: number, key: number): number => {
        const context = this.current();
        const id = this.id(namespace, key);
        return context.pending.has(id) || context.fresh.has(id) ? 1 : 0;
      },
      ref_get: (name: number, length: number, out: number): number => {
        const found = this.current().refs.get(this.text(name, length));
        if (found === null) return HOST_NO_REFS;
        if (found === undefined) return 0;
        this.memory().set(found, out);
        return 1;
      },
      ref_cas: (name: number, length: number, expected: number, next: number): number => {
        const memory = this.memory();
        const expectedHash = expected === 0 ? null : memory.slice(expected, expected + HASH_BYTES);
        const swapped = this.current().refs.cas(this.text(name, length), expectedHash, memory.slice(next, next + HASH_BYTES));
        if (swapped === null) return HOST_NO_REFS;
        return swapped ? 1 : 0;
      },
      ref_list: (prefix: number, length: number): bigint => {
        const listed = this.current().refs.list(this.text(prefix, length));
        if (listed === null) return BigInt(HOST_NO_REFS);
        this.staged = encodeRefs(listed);
        return BigInt(this.staged.length);
      },
      ref_take: (out: number): void => {
        if (this.staged === null) throw new Error("ref_take without ref_list");
        this.memory().set(this.staged, out);
        this.staged = null;
      },
    };
  }
}
