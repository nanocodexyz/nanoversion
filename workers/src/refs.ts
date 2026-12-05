import { sameBytes } from "./codec";

export interface RefView {
  get(name: string): Uint8Array | undefined;
  list(prefix: string): [string, Uint8Array][];
}

export class RefOverlay implements RefView {
  readonly changes = new Map<string, Uint8Array>();
  constructor(private base: RefView) {}
  get(name: string): Uint8Array | undefined {
    return this.changes.get(name) ?? this.base.get(name);
  }
  cas(name: string, expected: Uint8Array | null, next: Uint8Array): boolean {
    if (!sameBytes(this.get(name) ?? null, expected)) return false;
    this.changes.set(name, next);
    return true;
  }
  list(prefix: string): [string, Uint8Array][] {
    const merged = new Map(this.base.list(prefix));
    for (const [name, hash] of this.changes) if (name.startsWith(prefix)) merged.set(name, hash);
    return [...merged].sort(([left], [right]) => (left < right ? -1 : left > right ? 1 : 0));
  }
}

export class DurableRefs implements RefView {
  constructor(private refs: Map<string, Uint8Array>) {}
  get(name: string): Uint8Array | undefined {
    return this.refs.get(name);
  }
  list(prefix: string): [string, Uint8Array][] {
    return [...this.refs].filter(([name]) => name.startsWith(prefix));
  }
}
