import { type Answer, toHex } from "../codec";
import { type Call } from "../steps";
import { HUB_NAME, type Summary, summarize } from "./api";
import { Reader, decodeChangeset, decodeLand, decodeWriteResponse, writeLandRef } from "./wire";

export const LIVE_PATH = "/v1/ui/live";
export const FLUSH_INTERVAL_MS = 250;
export const DETAIL_LANDS_MAX = 12;
export const RELAY_LANDS_MAX = 24;
export const FEED_LANDS_MAX = 60;
export const PERSIST_INTERVAL_MS = 2000;
export const RELAYED_HEADS_MAX = 4096;
export const SERIES_SECONDS = 61;
export const AGENT_WINDOW_MS = 60_000;
export const AGENTS_MAX = 4096;
export const ITEM_AUTHORS_MAX = 256;
const FEED_KEY = "ui/feed";

export interface LandEvent extends Summary {
  repo: string;
  ref: string;
  previous: string | null;
  rebased: boolean;
  attempts: number;
}

export interface LiveStats {
  lands: number;
  rebased: number;
  conflicts: number;
  refused: number;
  authors: string[];
}

export interface LiveItem {
  repo: string;
  heads: Record<string, string>;
  lands: LandEvent[];
  more: number;
  stats?: LiveStats;
}

export interface Snapshot {
  type: "hello";
  repo: string;
  heads: Record<string, string>;
  feed: LandEvent[];
  series: { lands: number[]; rebased: number[]; conflicts: number[]; refused: number[] };
  agents: number;
  now: number;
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

export function emptyStats(): LiveStats {
  return { lands: 0, rebased: 0, conflicts: 0, refused: 0, authors: [] };
}

export function addStats(into: LiveStats, from: LiveStats | undefined): void {
  if (from === undefined) return;
  into.lands += from.lands;
  into.rebased += from.rebased;
  into.conflicts += from.conflicts;
  into.refused += from.refused;
  for (const author of from.authors) if (into.authors.length < ITEM_AUTHORS_MAX && !into.authors.includes(author)) into.authors.push(author);
}

export class Ring {
  private buckets: Float64Array;
  private head = 0;
  constructor(private seconds: number) {
    this.buckets = new Float64Array(seconds);
  }
  private advance(ms: number): void {
    const second = Math.floor(ms / 1000);
    if (second <= this.head) return;
    const steps = Math.min(second - this.head, this.seconds);
    for (let step = 0; step < steps; step++) this.buckets[(second - step) % this.seconds] = 0;
    this.head = second;
  }
  add(count: number, ms: number): void {
    this.advance(ms);
    this.buckets[Math.floor(ms / 1000) % this.seconds] += count;
  }
  values(ms: number): number[] {
    this.advance(ms);
    const out: number[] = [];
    for (let back = this.seconds - 1; back >= 1; back--) out.push(this.buckets[(this.head - back + this.seconds) % this.seconds]);
    return out;
  }
}

function writeAuthor(body: Uint8Array): string {
  const reader = new Reader(body);
  reader.optionHash();
  return reader.str();
}

function isLand(call: Call): "land" | "write" | null {
  const path = call.target.split("?")[0];
  if (path.startsWith("/v1/land/")) return "land";
  if (path === "/v1/write") return "write";
  return null;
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
  private outbox: LiveItem | null = null;
  private outboxTimer: ReturnType<typeof setTimeout> | null = null;
  private lastSend = 0;
  private series = { lands: new Ring(SERIES_SECONDS), rebased: new Ring(SERIES_SECONDS), conflicts: new Ring(SERIES_SECONDS), refused: new Ring(SERIES_SECONDS) };
  private agents = new Map<string, number>();
  readonly totals = { published: 0, flushes: 0, lands: 0, detailed: 0, hubErrors: 0, relayed: 0, sends: 0 };

  constructor(
    private state: DurableObjectState,
    private repo: string,
    private refs: Map<string, Uint8Array>,
    private hub: DurableObjectNamespace | undefined,
    private read: (call: Call) => Promise<Answer>,
    private relay: ((item: LiveItem) => void) | null = null,
  ) {}

  async accept(request: Request): Promise<Response> {
    const hello = await this.snapshot();
    if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") return Response.json(hello, { headers: { "cache-control": "no-store" } });
    return upgrade(this.state, request, () => hello);
  }

  async snapshot(): Promise<Snapshot> {
    const now = Date.now();
    const feed = await this.loadFeed();
    let agents = 0;
    for (const [author, seen] of this.agents) {
      if (now - seen <= AGENT_WINDOW_MS) agents++;
      else this.agents.delete(author);
    }
    return {
      type: "hello",
      repo: this.repo,
      heads: this.heads(),
      feed,
      series: { lands: this.series.lands.values(now), rebased: this.series.rebased.values(now), conflicts: this.series.conflicts.values(now), refused: this.series.refused.values(now) },
      agents,
      now,
    };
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
      const stats = emptyStats();
      for (const item of taken) {
        for (const [name, hash] of item.changes) if (!name.startsWith("nv/")) heads[name] = hash;
        item.batch.forEach((call, index) => {
          try {
            const kind = isLand(call);
            const answer = item.answers[index];
            if (kind === null || answer === undefined) return;
            if (kind === "write" && stats.authors.length < ITEM_AUTHORS_MAX) {
              const author = writeAuthor(call.body);
              if (!stats.authors.includes(author)) stats.authors.push(author);
            }
            if (answer.status === 409) stats.conflicts++;
            else if (answer.status !== 200) stats.refused++;
            const found = landedOf(call, answer);
            if (found === null) return;
            landed.push(found);
            stats.lands++;
            if (found.land.rebased) stats.rebased++;
          } catch {}
        });
      }
      const detailed = landed.slice(-DETAIL_LANDS_MAX);
      const lands: LandEvent[] = [];
      for (const { ref, land } of detailed) {
        const answer = await this.read({ method: "GET", target: "/v1/changeset/" + land.id, body: new Uint8Array(0) });
        if (answer.status !== 200) continue;
        const summary = summarize(decodeChangeset(land.id, answer.body));
        if (stats.authors.length < ITEM_AUTHORS_MAX && !stats.authors.includes(summary.author)) stats.authors.push(summary.author);
        lands.push({ ...summary, repo: this.repo, ref, previous: land.previous, rebased: land.rebased, attempts: land.attempts });
      }
      this.totals.flushes++;
      this.totals.lands += landed.length;
      this.totals.detailed += lands.length;
      const item: LiveItem = { repo: this.repo, heads, lands, more: landed.length - lands.length, stats };
      if (this.relay !== null) this.relay(item);
      else await this.relayed(item);
    } finally {
      this.timer = null;
      if (this.pending.length > 0) this.timer = setTimeout(() => void this.flush(), FLUSH_INTERVAL_MS);
    }
  }

  async relayed(item: LiveItem): Promise<void> {
    this.totals.relayed++;
    if (this.relayedHeads.size > RELAYED_HEADS_MAX) this.relayedHeads.clear();
    for (const [name, hash] of Object.entries(item.heads)) this.relayedHeads.set(name, hash);
    const now = Date.now();
    const stats = item.stats ?? { ...emptyStats(), lands: item.lands.length + item.more };
    this.series.lands.add(stats.lands, now);
    this.series.rebased.add(stats.rebased, now);
    this.series.conflicts.add(stats.conflicts, now);
    this.series.refused.add(stats.refused, now);
    if (this.agents.size > AGENTS_MAX) this.agents.clear();
    for (const author of stats.authors) this.agents.set(author, now);
    if (this.outbox === null) this.outbox = { repo: item.repo, heads: { ...item.heads }, lands: [...item.lands], more: item.more, stats: { ...emptyStats(), authors: [] } };
    else {
      Object.assign(this.outbox.heads, item.heads);
      this.outbox.lands.push(...item.lands);
      this.outbox.more += item.more;
    }
    addStats(this.outbox.stats!, stats);
    if (this.outbox.lands.length > RELAY_LANDS_MAX) {
      this.outbox.more += this.outbox.lands.length - RELAY_LANDS_MAX;
      this.outbox.lands.splice(0, this.outbox.lands.length - RELAY_LANDS_MAX);
    }
    const feed = await this.loadFeed();
    feed.push(...item.lands);
    if (feed.length > FEED_LANDS_MAX) feed.splice(0, feed.length - FEED_LANDS_MAX);
    if (item.lands.length > 0) this.persistSoon();
    if (this.outboxTimer === null) this.outboxTimer = setTimeout(() => this.send(), Math.max(0, this.lastSend + FLUSH_INTERVAL_MS - Date.now()));
  }

  private send(): void {
    this.outboxTimer = null;
    this.lastSend = Date.now();
    const item = this.outbox;
    this.outbox = null;
    if (item === null) return;
    this.totals.sends++;
    let agents = 0;
    for (const seen of this.agents.values()) if (this.lastSend - seen <= AGENT_WINDOW_MS) agents++;
    broadcast(this.state, { type: "lands", items: [item], agents });
    if (this.hub) {
      const stub = this.hub.get(this.hub.idFromName(HUB_NAME));
      stub
        .fetch("https://hub/hub/publish", { method: "POST", body: JSON.stringify(item) })
        .then((response) => response.body?.cancel())
        .catch(() => this.totals.hubErrors++);
    }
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
