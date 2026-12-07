import { FEED_LANDS_MAX, LIVE_FLUSH_MS, type LandEvent, type LiveItem, PERSIST_INTERVAL_MS, Ring, SERIES_SECONDS, broadcast, upgrade } from "./live";

const REPO_KEY_PREFIX = "repo/";
const FEED_KEY = "feed";
const HUB_FEED_MAX = FEED_LANDS_MAX * 2;
const REPO_ROUTE_PREFIX = "/hub/repo/";
export const HUB_REPOS_MAX = 48;

export interface RepoRecord {
  name: string;
  heads: Record<string, string>;
  lands: number;
  updated: number;
  last: LandEvent | null;
  rates?: number[];
}

export interface HubSnapshot {
  type: "hello";
  repos: RepoRecord[];
  repoCount: number;
  landsTotal: number;
  feed: LandEvent[];
  now: number;
}

export class HubObject implements DurableObject {
  private repos = new Map<string, RepoRecord>();
  private recent: string[] = [];
  private landsTotal = 0;
  private rings = new Map<string, Ring>();
  private feed: LandEvent[] = [];
  private pending = new Map<string, LiveItem>();
  private dirty = new Set<string>();
  private timer: ReturnType<typeof setTimeout> | null = null;
  private persistTimer: ReturnType<typeof setTimeout> | null = null;
  private lastFlush = 0;
  private lastPersist = 0;

  constructor(
    private state: DurableObjectState,
    _env: unknown,
  ) {
    state.blockConcurrencyWhile(async () => {
      const loaded = [...(await state.storage.list<RepoRecord>({ prefix: REPO_KEY_PREFIX })).values()];
      for (const record of loaded) {
        this.repos.set(record.name, record);
        this.landsTotal += record.lands;
      }
      this.recent = loaded
        .sort((left, right) => right.updated - left.updated || left.name.localeCompare(right.name))
        .slice(0, HUB_REPOS_MAX)
        .map((record) => record.name);
      this.feed = (await state.storage.get<LandEvent[]>(FEED_KEY)) ?? [];
    });
  }

  async fetch(request: Request): Promise<Response> {
    const path = new URL(request.url).pathname;
    if (path === "/hub/live") {
      const all = new URL(request.url).searchParams.has("all");
      const hello: HubSnapshot = { type: "hello", repos: all ? this.listAll() : this.list(), repoCount: this.repos.size, landsTotal: this.landsTotal, feed: this.feed, now: Date.now() };
      if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") {
        return Response.json(hello, { headers: { "cache-control": "no-store" } });
      }
      return upgrade(this.state, request, () => hello);
    }
    if (path.startsWith(REPO_ROUTE_PREFIX)) {
      let name = path.slice(REPO_ROUTE_PREFIX.length);
      try {
        name = decodeURIComponent(name);
      } catch {
        return new Response("bad repo", { status: 400 });
      }
      const record = this.repos.get(name);
      if (record === undefined) return new Response("not found", { status: 404 });
      return Response.json(this.withRates(record, Date.now()), { headers: { "cache-control": "no-store" } });
    }
    if (path === "/hub/list") return Response.json(this.listAll());
    if (path === "/hub/publish" && request.method === "POST") {
      this.publish((await request.json()) as LiveItem);
      return new Response(null, { status: 204 });
    }
    return new Response("no route", { status: 404 });
  }

  private list(): RepoRecord[] {
    const now = Date.now();
    return this.recent.map((name) => this.withRates(this.repos.get(name)!, now));
  }

  private listAll(): RepoRecord[] {
    const now = Date.now();
    return [...this.repos.values()]
      .sort((left, right) => right.updated - left.updated || left.name.localeCompare(right.name))
      .map((record) => this.withRates(record, now));
  }

  private withRates(record: RepoRecord, now = Date.now()): RepoRecord {
    const ring = this.rings.get(record.name);
    return { ...record, rates: ring === undefined ? [] : ring.values(now) };
  }

  private publish(item: LiveItem): void {
    const record = this.repos.get(item.repo) ?? { name: item.repo, heads: {}, lands: 0, updated: 0, last: null };
    Object.assign(record.heads, item.heads);
    const count = item.stats?.lands ?? item.lands.length + item.more;
    record.lands += count;
    this.landsTotal += count;
    record.updated = Date.now();
    let ring = this.rings.get(item.repo);
    if (ring === undefined) {
      ring = new Ring(SERIES_SECONDS);
      this.rings.set(item.repo, ring);
    }
    ring.add(count, record.updated);
    record.last = item.lands[item.lands.length - 1] ?? record.last;
    this.repos.set(item.repo, record);
    const at = this.recent.indexOf(item.repo);
    if (at !== 0) {
      if (at > 0) this.recent.splice(at, 1);
      this.recent.unshift(item.repo);
      if (this.recent.length > HUB_REPOS_MAX) this.recent.length = HUB_REPOS_MAX;
    }
    this.dirty.add(item.repo);
    const queued = this.pending.get(item.repo);
    if (queued) {
      Object.assign(queued.heads, item.heads);
      queued.lands.push(...item.lands);
      queued.more += item.more;
    } else {
      this.pending.set(item.repo, { ...item, heads: { ...item.heads }, lands: [...item.lands] });
    }
    if (this.timer === null) this.timer = setTimeout(() => this.flush(), Math.max(0, this.lastFlush + LIVE_FLUSH_MS * 2 - Date.now()));
  }

  private flush(): void {
    this.timer = null;
    this.lastFlush = Date.now();
    const items = [...this.pending.values()];
    this.pending.clear();
    for (const item of items) {
      const keep = item.lands.slice(-FEED_LANDS_MAX / 4);
      item.more += item.lands.length - keep.length;
      item.lands = keep;
      this.feed.push(...keep);
    }
    if (this.feed.length > HUB_FEED_MAX) this.feed.splice(0, this.feed.length - HUB_FEED_MAX);
    if (items.length > 0) broadcast(this.state, { type: "lands", items, repos: items.map((item) => this.withRates(this.repos.get(item.repo)!)), repoCount: this.repos.size, landsTotal: this.landsTotal });
    if (this.dirty.size > 0) {
      const due = this.lastPersist + PERSIST_INTERVAL_MS - Date.now();
      if (due <= 0) this.persist();
      else if (this.persistTimer === null) this.persistTimer = setTimeout(() => this.persist(), due);
    }
  }

  private persist(): void {
    this.persistTimer = null;
    if (this.dirty.size === 0) return;
    this.lastPersist = Date.now();
    const entries: Record<string, unknown> = { [FEED_KEY]: this.feed };
    for (const name of this.dirty) entries[REPO_KEY_PREFIX + name] = this.repos.get(name);
    this.dirty.clear();
    void this.state.storage.put(entries, { allowUnconfirmed: true });
  }
}
