import { BINARY_TYPE } from "./codec";
import { Engine } from "./engine";
import nanoversionWasm from "../build/nanoversion.wasm";

export interface Env {
  OBJECTS: R2Bucket;
  REPOS: DurableObjectNamespace<import("./repo").RepoObject>;
  HUB?: DurableObjectNamespace;
  CACHE_BYTES_MAX: string;
  REPO_CACHE_BYTES_MAX: string;
  MIRROR_REFS?: string;
  FLUSH_DELAY_MS?: string;
  LANES?: string;
  NV_AUTH_KEYS?: string;
}

export const DEFAULT_REPO = "default";
const REPO_NAME = /^[a-z0-9][a-z0-9_-]{0,62}$/;

let engine: Engine | null = null;

export function engines(): Engine {
  engine ??= new Engine(nanoversionWasm);
  return engine;
}

export function dropEngine(): void {
  engine = null;
}

export function scratchEngines(): () => Engine {
  const scratch = new Engine(nanoversionWasm);
  return () => scratch;
}

export function route(pathname: string): { repo: string; path: string } | null {
  if (pathname.startsWith("/v1/")) return { repo: DEFAULT_REPO, path: pathname };
  const slash = pathname.indexOf("/", 1);
  if (slash < 0) return null;
  const repo = pathname.slice(1, slash);
  const path = pathname.slice(slash);
  if (!REPO_NAME.test(repo) || !path.startsWith("/v1/")) return null;
  return { repo, path };
}

export function toResponse(answer: { status: number; headers: string[][]; body: Uint8Array }, extra: Record<string, string> = {}): Response {
  const headers = new Headers(answer.headers as [string, string][]);
  for (const [name, value] of Object.entries(extra)) headers.set(name, value);
  return new Response(answer.body, { status: answer.status, headers });
}

export function binary(body: Uint8Array, headers: Record<string, string> = {}): Response {
  return new Response(body, { status: 200, headers: { "content-type": BINARY_TYPE, ...headers } });
}
