import { Combiner, REF_KEY_PREFIX } from "./combiner";
import { ObjectCache } from "./objects";
import { type Env, engines, route, toResponse } from "./serve";

export class RepoObject implements DurableObject {
  private refs = new Map<string, Uint8Array>();
  private combiner: Combiner | null = null;

  constructor(
    private state: DurableObjectState,
    private env: Env,
  ) {
    state.blockConcurrencyWhile(async () => {
      const stored = await state.storage.list<Uint8Array>({ prefix: REF_KEY_PREFIX });
      for (const [key, hash] of stored) this.refs.set(key.slice(REF_KEY_PREFIX.length), new Uint8Array(hash));
    });
  }

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    const routed = route(url.pathname);
    if (routed === null) return new Response("no route", { status: 404 });
    this.combiner ??= new Combiner(
      engines,
      this.env.OBJECTS,
      this.state.storage,
      this.refs,
      new ObjectCache(Number(this.env.REPO_CACHE_BYTES_MAX)),
      routed.repo,
    );
    if (routed.path === "/v1/stats") return new Response(this.combiner.stats(), { headers: { "content-type": "text/plain" } });
    const call = { method: request.method, target: routed.path + url.search, body: new Uint8Array(await request.arrayBuffer()) };
    const answer = request.method === "GET" ? await this.combiner.read(call) : await this.combiner.submit(call);
    return toResponse(answer);
  }
}
