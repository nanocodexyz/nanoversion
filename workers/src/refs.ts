import { sameBytes } from "./codec";

export const DICTIONARY_REF = "nv/dictionary";

export interface HostRefs {
  get(name: string): Uint8Array | undefined | null;
  cas(name: string, expected: Uint8Array | null, next: Uint8Array): boolean | null;
  list(prefix: string): [string, Uint8Array][] | null;
}

export class RefOverlay implements HostRefs {
  readonly changes = new Map<string, Uint8Array>();
  constructor(private base: Map<string, Uint8Array>) {}
  get(name: string): Uint8Array | undefined {
    return this.changes.get(name) ?? this.base.get(name);
  }
  cas(name: string, expected: Uint8Array | null, next: Uint8Array): boolean {
    if (!sameBytes(this.get(name) ?? null, expected)) return false;
    this.changes.set(name, next);
    return true;
  }
  list(prefix: string): [string, Uint8Array][] {
    const merged = new Map([...this.base].filter(([name]) => name.startsWith(prefix)));
    for (const [name, hash] of this.changes) if (name.startsWith(prefix)) merged.set(name, hash);
    return [...merged].sort(([left], [right]) => (left < right ? -1 : left > right ? 1 : 0));
  }
}

export class DictionaryRef implements HostRefs {
  constructor(private hash: Uint8Array | undefined) {}
  get(name: string): Uint8Array | undefined | null {
    return name === DICTIONARY_REF ? this.hash : null;
  }
  cas(): boolean | null {
    return null;
  }
  list(): [string, Uint8Array][] | null {
    return null;
  }
}
