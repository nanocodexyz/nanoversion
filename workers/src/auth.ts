import { type Engine } from "./engine";
import { encodeCall } from "./codec";

const encoder = new TextEncoder();

function text(value: string): Uint8Array {
  const bytes = encoder.encode(value);
  const out = new Uint8Array(4 + bytes.length);
  new DataView(out.buffer).setUint32(0, bytes.length, true);
  out.set(bytes, 4);
  return out;
}

export function encodeAuthorize(keys: string, repo: string, nowS: number, authorization: string, method: string, target: string, body: Uint8Array): Uint8Array {
  const now = new Uint8Array(8);
  new DataView(now.buffer).setBigUint64(0, BigInt(Math.floor(nowS)), true);
  const parts = [text(keys), text(repo), now, text(authorization), encodeCall(0, method, target, body)];
  const out = new Uint8Array(parts.reduce((sum, part) => sum + part.length, 0));
  let offset = 0;
  for (const part of parts) {
    out.set(part, offset);
    offset += part.length;
  }
  return out;
}

export async function authorize(engine: Engine, keys: string | undefined, repo: string, request: Request, target: string, endpoint: string): Promise<Response | null> {
  if (keys === undefined || keys === "") return null;
  const body = request.method === "POST" && endpoint === "write" ? new Uint8Array(await request.clone().arrayBuffer()) : new Uint8Array();
  const input = encodeAuthorize(keys, repo, Date.now() / 1000, request.headers.get("authorization") ?? "", request.method, target, body);
  const refused = engine.authorize(input);
  if (refused === null) return null;
  return new Response(refused.body, { status: refused.status, headers: refused.headers });
}
