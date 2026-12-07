import { FEED_LANDS_MAX, LIVE_FLUSH_MS, type LandEvent, type LiveItem, PERSIST_INTERVAL_MS, Ring, SERIES_SECONDS, broadcast, upgrade } from "./live";

const REPO_KEY_PREFIX = "repo/";
const FEED_KEY = "feed";
const SUMMARY_KEY = "summary";
const HUB_FEED_MAX = 120;
const HUB_HEADS_MAX = 32;
const HELLO_REPOS_MAX = 32;
const HELLO_FEED_MAX = 40;
const HELLO_HEADS_MAX = 8;
const PINNED_HEADS = ["main", "master"];
const REPO_ROUTE_PREFIX = "/hub/repo/";
const REPO_CACHE_MAX = 256;
const MIGRATE_PAGE = 512;
const PUT_KEYS_MAX = 120;
export const HUB_REPOS_MAX = 48;
export const HUB_LIST_PAGE_MAX = 1000;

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

export interface HubPage {
  repos: RepoRecord[];
  next?: string;
}

interface Summary {
  repoCount: number;
  landsTotal: number;
  recent: string[];
}

interface Pending {
  item: LiveItem;
  record: RepoRecord;
}

function boundHeads(heads: Record<string, string>, incoming?: Record<string, string>): void {
  if (incoming !== undefined) {
    for (const name in incoming) {
      delete heads[name];
      heads[name] = incoming[name];
    }
  }
  const names = Object.keys(heads);
  let excess = names.length - HUB_HEADS_MAX;
  for (const name of names) {
    if (excess <= 0) break;
    if (PINNED_HEADS.includes(name)) continue;
    delete heads[name];
    excess--;
  }
}

function helloHeads(heads: Record<string, string>): Record<string, string> {
  const out: Record<string, string> = {};
  for (const name of PINNED_HEADS) if (name in heads) out[name] = heads[name];
  const names = Object.keys(heads);
  for (let at = names.length - 1; at >= 0 && Object.keys(out).length < HELLO_HEADS_MAX; at--) out[names[at]] = heads[names[at]];
  return out;
}

function helloLand(land: LandEvent): LandEvent {
  const { parents: _parents, previous: _previous, ...rest } = land as LandEvent & { parents?: string[] };
  return rest as LandEvent;
}

const byRecency = (left: RepoRecord, right: RepoRecord): number => right.updated - left.updated || left.name.localeCompare(right.name);

export class HubObject implements DurableObject {
  private repos = new Map<string, RepoRecord>();
  private rings = new Map<string, Ring>();
  private recent: string[] = [];
  private repoCount = 0;
  private landsTotal = 0;
  private feed: LandEvent[] = [];
  private pending = new Map<string, Pending>();
  private dirty = new Map<string, RepoRecord>();
  private timer: ReturnType<typeof setTimeout> | null = null;
  private persistTimer: ReturnType<typeof setTimeout> | null = null;
  private lastFlush = 0;
  private lastPersist = 0;

  constructor(
    private state: DurableObjectState,
    _env: unknown,
  ) {
    state.blockConcurrencyWhile(async () => {
      const stored = await state.storage.get<Summary | LandEvent[]>([SUMMARY_KEY, FEED_KEY]);
      this.feed = ((stored.get(FEED_KEY) as LandEvent[] | undefined) ?? []).slice(-HUB_FEED_MAX);
      const summary = stored.get(SUMMARY_KEY) as Summary | undefined;
      if (summary === undefined) {
        await this.migrate();
        return;
      }
      this.repoCount = summary.repoCount;
      this.landsTotal = summary.landsTotal;
      await this.adopt(summary.recent);
    });
  }

  private async adopt(names: string[]): Promise<void> {
    const records = await this.state.storage.get<RepoRecord>(names.map((name) => REPO_KEY_PREFIX + name));
    this.recent = names.filter((name) => records.has(REPO_KEY_PREFIX + name));
    for (let index = this.recent.length - 1; index >= 0; index--) {
      const record = records.get(REPO_KEY_PREFIX + this.recent[index])!;
      boundHeads(record.heads);
      this.repos.set(this.recent[index], record);
    }
  }

  private async migrate(): Promise<void> {
    let top: { name: string; updated: number }[] = [];
    let startAfter: string | undefined;
    for (;;) {
      const page = await this.state.storage.list<RepoRecord>({ prefix: REPO_KEY_PREFIX, limit: MIGRATE_PAGE, startAfter });
      for (const record of page.values()) {
        this.repoCount++;
        this.landsTotal += record.lands;
        top.push({ name: record.name, updated: record.updated });
      }
      top.sort((left, right) => right.updated - left.updated || left.name.localeCompare(right.name));
      top = top.slice(0, HUB_REPOS_MAX);
      if (page.size < MIGRATE_PAGE) break;
      startAfter = [...page.keys()].pop();
    }
    await this.adopt(top.map((entry) => entry.name));
    if (this.repoCount > 0) await this.state.storage.put(SUMMARY_KEY, this.summary());
  }

  private summary(): Summary {
    return { repoCount: this.repoCount, landsTotal: this.landsTotal, recent: this.recent };
  }

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    const path = url.pathname;
    if (path === "/hub/live") {
      if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") {
        return Response.json(this.hello(), { headers: { "cache-control": "no-store" } });
      }
      return upgrade(this.state, request, () => this.hello());
    }
    if (path.startsWith(REPO_ROUTE_PREFIX)) {
      let name = path.slice(REPO_ROUTE_PREFIX.length);
      try {
        name = decodeURIComponent(name);
      } catch {
        return new Response("bad repo", { status: 400 });
      }
      const record = this.repos.get(name) ?? (await this.state.storage.get<RepoRecord>(REPO_KEY_PREFIX + name));
      if (record === undefined) return new Response("not found", { status: 404 });
      return Response.json(this.withRates(record, Date.now()), { headers: { "cache-control": "no-store" } });
    }
    if (path === "/hub/list") {
      const limit = Math.min(HUB_LIST_PAGE_MAX, Math.max(1, Math.trunc(Number(url.searchParams.get("limit"))) || HUB_LIST_PAGE_MAX));
      return Response.json(await this.page(limit, url.searchParams.get("after")), { headers: { "cache-control": "no-store" } });
    }
    if (path === "/hub/publish" && request.method === "POST") {
      const item = (await request.json()) as LiveItem;
      if (!this.repos.has(item.repo)) await this.state.blockConcurrencyWhile(() => this.load(item.repo));
      this.publish(item);
      return new Response(null, { status: 204 });
    }
    return new Response("no route", { status: 404 });
  }

  private hello(): HubSnapshot {
    const now = Date.now();
    const repos = this.recent.slice(0, HELLO_REPOS_MAX).map((name) => {
      const record = this.repos.get(name)!;
      return this.withRates({ ...record, heads: helloHeads(record.heads), last: record.last === null ? null : helloLand(record.last) }, now);
    });
    return { type: "hello", repos, repoCount: this.repoCount, landsTotal: this.landsTotal, feed: this.feed.slice(-HELLO_FEED_MAX).map(helloLand), now };
  }

  private async page(limit: number, after: string | null): Promise<HubPage> {
    const now = Date.now();
    const listed = await this.state.storage.list<RepoRecord>({ prefix: REPO_KEY_PREFIX, limit: limit + 1, startAfter: after === null ? undefined : REPO_KEY_PREFIX + after });
    const records = [...listed.values()];
    const more = records.length > limit;
    if (more) records.length = limit;
    const repos = records.map((record) => this.withRates(this.repos.get(record.name) ?? record, now)).sort(byRecency);
    return more ? { repos, next: records[records.length - 1].name } : { repos };
  }

  private withRates(record: RepoRecord, now = Date.now()): RepoRecord {
    const ring = this.rings.get(record.name);
    return { ...record, rates: ring === undefined ? [] : ring.values(now) };
  }

  private async load(name: string): Promise<void> {
    if (this.repos.has(name)) return;
    let record = await this.state.storage.get<RepoRecord>(REPO_KEY_PREFIX + name);
    if (record === undefined) {
      record = { name, heads: {}, lands: 0, updated: 0, last: null };
      this.repoCount++;
    } else {
      boundHeads(record.heads);
    }
    this.repos.set(name, record);
  }

  private touch(name: string, record: RepoRecord): void {
    this.repos.delete(name);
    this.repos.set(name, record);
    while (this.repos.size > REPO_CACHE_MAX) {
      const oldest = this.repos.keys().next().value as string;
      this.repos.delete(oldest);
      this.rings.delete(oldest);
    }
    const at = this.recent.indexOf(name);
    if (at !== 0) {
      if (at > 0) this.recent.splice(at, 1);
      this.recent.unshift(name);
      if (this.recent.length > HUB_REPOS_MAX) this.recent.length = HUB_REPOS_MAX;
    }
  }

  private publish(item: LiveItem): void {
    const record = this.repos.get(item.repo)!;
    boundHeads(record.heads, item.heads);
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
    this.touch(item.repo, record);
    this.dirty.set(item.repo, record);
    const queued = this.pending.get(item.repo);
    if (queued) {
      boundHeads(queued.item.heads, item.heads);
      queued.item.lands.push(...item.lands);
      queued.item.more += item.more;
      queued.record = record;
    } else {
      const heads: Record<string, string> = {};
      boundHeads(heads, item.heads);
      this.pending.set(item.repo, { item: { ...item, heads, lands: [...item.lands] }, record });
    }
    if (this.timer === null) this.timer = setTimeout(() => this.flush(), Math.max(0, this.lastFlush + LIVE_FLUSH_MS * 2 - Date.now()));
  }

  private flush(): void {
    this.timer = null;
    this.lastFlush = Date.now();
    const entries = [...this.pending.values()];
    this.pending.clear();
    const items = entries.map((entry) => entry.item);
    for (const item of items) {
      const keep = item.lands.slice(-FEED_LANDS_MAX / 4);
      item.more += item.lands.length - keep.length;
      item.lands = keep;
      this.feed.push(...keep);
    }
    if (this.feed.length > HUB_FEED_MAX) this.feed.splice(0, this.feed.length - HUB_FEED_MAX);
    if (items.length > 0) broadcast(this.state, { type: "lands", items, repos: entries.map((entry) => this.withRates(entry.record)), repoCount: this.repoCount, landsTotal: this.landsTotal });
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
    const writes = [...this.dirty].map(([name, record]) => [REPO_KEY_PREFIX + name, record] as const);
    this.dirty.clear();
    for (let at = 0; at < writes.length; at += PUT_KEYS_MAX) {
      const batch: Record<string, unknown> = Object.fromEntries(writes.slice(at, at + PUT_KEYS_MAX));
      if (at + PUT_KEYS_MAX >= writes.length) Object.assign(batch, { [FEED_KEY]: this.feed, [SUMMARY_KEY]: this.summary() });
      void this.state.storage.put(batch, { allowUnconfirmed: true });
    }
  }
}
