import { type Answer, toHex } from "../codec";
import { type Call } from "../steps";
import { HUB_NAME, type Summary, summarize } from "./api";
import { decodeChangeset, decodeLand, decodeWriteResponse, writeLandRef } from "./wire";

export const LIVE_PATH = "/v1/ui/live";
export const FLUSH_INTERVAL_MS = 250;
export const DETAIL_LANDS_MAX = 12;
export const FEED_LANDS_MAX = 60;
export const PERSIST_INTERVAL_MS = 2000;
export const RELAYED_HEADS_MAX = 4096;
const FEED_KEY = "ui/feed";

export interface LandEvent extends Summary {
  repo: string;
  ref: string;
  previous: string | null;
  rebased: boolean;
  attempts: number;
}

export interface LiveItem {
  repo: string;
  heads: Record<string, string>;
  lands: LandEvent[];
  more: number;
}

interface Published {
  changes: [string, string][];
  batch: Call[];
  answers: Answer[];
}

export function upgrade(state: DurableObjectState, request: Request, hello: () => unknown): Response {
  if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") return new Response("want a WebSocket upgrade", { status: 426 });
  const pair = new WebSocketPair();
  const [client, server] = Object.values(pair);
  state.acceptWebSocket(server);
  state.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
  server.send(JSON.stringify(hello()));
  return new Response(null, { status: 101, webSocket: client });
}

export function broadcast(state: DurableObjectState, message: unknown): void {
  const text = JSON.stringify(message);
  for (const socket of state.getWebSockets()) {
    try {
      socket.send(text);
    } catch {}
  }
}

function landedOf(call: Call, answer: Answer): { ref: string; land: ReturnType<typeof decodeLand> } | null {
  if (answer.status !== 200) return null;
  const path = call.target.split("?")[0];
  if (path.startsWith("/v1/land/")) {
    const rest = path.slice("/v1/land/".length);
    const slash = rest.lastIndexOf("/");
    return { ref: decodeURIComponent(rest.slice(0, slash)), land: decodeLand(answer.body) };
  }
  if (path === "/v1/write") {
    const land = decodeWriteResponse(answer.body);
    const ref = land === null ? null : writeLandRef(call.body);
    return land === null || ref === null ? null : { ref, land };
  }
  return null;
}

export class RepoLive {
  private pending: Published[] = [];
  private timer: ReturnType<typeof setTimeout> | null = null;
  private lastFlush = 0;
  private lastPersist = 0;
  private persistTimer: ReturnType<typeof setTimeout> | null = null;
  private feed: LandEvent[] | null = null;
  private relayedHeads = new Map<string, string>();
  readonly totals = { published: 0, flushes: 0, lands: 0, detailed: 0, hubErrors: 0 };

  constructor(
    private state: DurableObjectState,
    private repo: string,
    private refs: Map<string, Uint8Array>,
    private hub: DurableObjectNamespace | undefined,
    private read: (call: Call) => Promise<Answer>,
    private relay: ((item: LiveItem) => void) | null = null,
  ) {}

  async accept(request: Request): Promise<Response> {
    const feed = await this.loadFeed();
    return upgrade(this.state, request, () => ({ type: "hello", repo: this.repo, heads: this.heads(), feed }));
  }

  published(changes: Map<string, Uint8Array>, batch: Call[], answers: Answer[]): void {
    this.totals.published++;
    try {
      this.pending.push({ changes: [...changes].map(([name, hash]) => [name, toHex(hash)]), batch, answers });
    } catch {
      return;
    }
    if (this.timer === null) this.timer = setTimeout(() => void this.flush(), Math.max(0, this.lastFlush + FLUSH_INTERVAL_MS - Date.now()));
  }

  private heads(): Record<string, string> {
    const out: Record<string, string> = Object.fromEntries(this.relayedHeads);
    for (const [name, hash] of this.refs) if (!name.startsWith("nv/")) out[name] = toHex(hash);
    return out;
  }

  private async loadFeed(): Promise<LandEvent[]> {
    this.feed ??= (await this.state.storage.get<LandEvent[]>(FEED_KEY)) ?? [];
    return this.feed;
  }

  private async flush(): Promise<void> {
    const taken = this.pending.splice(0);
    this.lastFlush = Date.now();
    try {
      const heads: Record<string, string> = {};
      const landed: { ref: string; land: ReturnType<typeof decodeLand> }[] = [];
      for (const item of taken) {
        for (const [name, hash] of item.changes) if (!name.startsWith("nv/")) heads[name] = hash;
        item.batch.forEach((call, index) => {
          try {
            const found = landedOf(call, item.answers[index]);
            if (found) landed.push(found);
          } catch {}
        });
      }
      const detailed = landed.slice(-DETAIL_LANDS_MAX);
      const lands: LandEvent[] = [];
      for (const { ref, land } of detailed) {
        const answer = await this.read({ method: "GET", target: "/v1/changeset/" + land.id, body: new Uint8Array(0) });
        if (answer.status !== 200) continue;
        const summary = summarize(decodeChangeset(land.id, answer.body));
        lands.push({ ...summary, repo: this.repo, ref, previous: land.previous, rebased: land.rebased, attempts: land.attempts });
      }
      this.totals.flushes++;
      this.totals.lands += landed.length;
      this.totals.detailed += lands.length;
      const item: LiveItem = { repo: this.repo, heads, lands, more: landed.length - lands.length };
      if (this.relay !== null) this.relay(item);
      else await this.relayed(item);
    } finally {
      this.timer = null;
      if (this.pending.length > 0) this.timer = setTimeout(() => void this.flush(), FLUSH_INTERVAL_MS);
    }
  }

  async relayed(item: LiveItem): Promise<void> {
    if (this.relayedHeads.size > RELAYED_HEADS_MAX) this.relayedHeads.clear();
    for (const [name, hash] of Object.entries(item.heads)) this.relayedHeads.set(name, hash);
    broadcast(this.state, { type: "lands", items: [item] });
    if (this.hub) {
      const stub = this.hub.get(this.hub.idFromName(HUB_NAME));
      stub
        .fetch("https://hub/hub/publish", { method: "POST", body: JSON.stringify(item) })
        .then((response) => response.body?.cancel())
        .catch(() => this.totals.hubErrors++);
    }
    const feed = await this.loadFeed();
    feed.push(...item.lands);
    if (feed.length > FEED_LANDS_MAX) feed.splice(0, feed.length - FEED_LANDS_MAX);
    if (item.lands.length > 0) this.persistSoon();
  }

  private persistSoon(): void {
    if (this.persistTimer !== null) return;
    this.persistTimer = setTimeout(
      () => {
        this.persistTimer = null;
        this.lastPersist = Date.now();
        if (this.feed) void this.state.storage.put(FEED_KEY, this.feed, { allowUnconfirmed: true });
      },
      Math.max(0, this.lastPersist + PERSIST_INTERVAL_MS - Date.now()),
    );
  }

  stats(): string {
    const lines = Object.entries(this.totals).map(([key, value]) => "ui_" + key + " " + value);
    lines.push("ui_sockets " + this.state.getWebSockets().length);
    return lines.join("\n") + "\n";
  }
}
