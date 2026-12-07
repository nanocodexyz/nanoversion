import { instant } from "nds/instant";
import { type Feed, type Item, feed, fill, flash, plural, rate, series, stamp, ticker } from "nds/live";

interface LandEvent {
  id: string;
  author: string;
  message: string;
  time: number;
  files: number;
  paths: { path: string; op: string }[];
  repo: string;
  ref: string;
  rebased: boolean;
  attempts: number;
}

interface LiveItem {
  repo: string;
  heads: Record<string, string>;
  lands: LandEvent[];
  more: number;
  stats?: { lands: number; rebased: number; conflicts: number };
}

interface RepoRecord {
  name: string;
  lands: number;
  updated: number;
  last: LandEvent | null;
  rates?: number[];
}

interface LiveMessage {
  type: "hello" | "lands";
  repos?: RepoRecord[];
  feed?: LandEvent[];
  items?: LiveItem[];
  agents?: number;
  lanes?: Record<string, number> | number[];
}

const FEED_ROWS_MAX = 80;
const SERIES_SECONDS = 61;
const HEAT_TAU_MS = 5000;
const HEAT_FLOOR = 0.08;
const HEAT_PAINT_MS = 250;
const PING_MS = 25_000;
const RETRY_MIN_MS = 300;
const RETRY_MAX_MS = 8_000;

let socketPath = "";
let socket: WebSocket | null = null;
let socketState = "connecting";
let retryMs = RETRY_MIN_MS;
let onMessage: ((msg: LiveMessage) => void) | null = null;
let teardown: (() => void) | null = null;

const firstLine = (s: string) => s.split("\n", 1)[0].trim() || "(no message)";
const lands = (item: LiveItem) => (item.stats ? item.stats.lands : item.lands.length + item.more);

function showState(state: string): void {
  socketState = state;
  for (const dot of document.querySelectorAll("[data-live]")) {
    dot.setAttribute("data-state", state);
    dot.setAttribute("title", state === "closed" ? "reconnecting" : "live");
  }
}

function open(path: string): void {
  if (path !== socketPath) return;
  const url = new URL(path, location.href);
  url.protocol = location.protocol === "https:" ? "wss:" : "ws:";
  const ws = new WebSocket(url);
  socket = ws;
  let ping: ReturnType<typeof setInterval> | undefined;
  ws.onopen = () => {
    retryMs = RETRY_MIN_MS;
    showState("open");
    ping = setInterval(() => ws.readyState === 1 && ws.send("ping"), PING_MS);
  };
  ws.onmessage = (event) => {
    if (typeof event.data !== "string" || event.data === "pong") return;
    showState("beat");
    setTimeout(() => ws.readyState === 1 && showState("open"), 120);
    onMessage?.(JSON.parse(event.data) as LiveMessage);
  };
  ws.onclose = () => {
    clearInterval(ping);
    if (socket !== ws) return;
    socket = null;
    showState("closed");
    setTimeout(() => open(path), retryMs);
    retryMs = Math.min(retryMs * 2, RETRY_MAX_MS);
  };
}

function ensureSocket(path: string): void {
  if (path === socketPath) return showState(socketState);
  const old = socket;
  socket = null;
  old?.close();
  socketPath = path;
  retryMs = RETRY_MIN_MS;
  if (path) open(path);
}

function landItems(land: LandEvent): Item[] {
  const items: Item[] = land.paths.map((p) => ({ deleted: p.op === "delete", text: p.path }));
  const extra = land.files - land.paths.length;
  if (extra > 0) items.push({ text: "+" + extra });
  return items;
}

function renderLand(tpl: HTMLTemplateElement, land: LandEvent, showRepo: boolean): HTMLElement {
  const el = stamp(tpl, {
    repo: showRepo ? { href: "/" + land.repo, text: land.repo } : undefined,
    ref: land.ref,
    message: { href: "/" + land.repo + "/changeset/" + land.id, text: firstLine(land.message) },
    author: land.author,
    files: plural(land.files, "file"),
    mode: { text: land.rebased ? "rebased" : "fast-forward", tone: land.rebased ? "accent" : "agent" },
    rounds: { hidden: land.attempts < 2, text: land.attempts + " rounds" },
    time: { ms: land.time },
    paths: { items: landItems(land) },
  });
  el.setAttribute("data-id", land.id);
  return el;
}

function laneHeat(page: Element): ((lanes: LiveMessage["lanes"]) => void) | null {
  const strip = page.querySelector<HTMLElement>("[data-heat]");
  if (!strip) return null;
  const cells = [...strip.children] as HTMLElement[];
  const heat = (JSON.parse(strip.getAttribute("data-heat") ?? "[]") as number[]).slice(0, cells.length);
  while (heat.length < cells.length) heat.push(0);
  let at = Date.now();
  let frame = 0;
  const paint = () => {
    frame = 0;
    const now = Date.now();
    const factor = Math.exp((at - now) / HEAT_TAU_MS);
    at = now;
    let max = 1;
    for (let i = 0; i < heat.length; i++) max = Math.max(max, (heat[i] *= factor));
    cells.forEach((cell, i) => (cell.style.opacity = (HEAT_FLOOR + (1 - HEAT_FLOOR) * Math.min(1, heat[i] / max)).toFixed(2)));
  };
  const timer = setInterval(paint, HEAT_PAINT_MS);
  const prev = teardown;
  teardown = () => {
    clearInterval(timer);
    cancelAnimationFrame(frame);
    prev?.();
  };
  return (lanes) => {
    if (!lanes || Array.isArray(lanes)) return;
    for (const [lane, count] of Object.entries(lanes)) if (Number(lane) < heat.length) heat[Number(lane)] += count;
    if (frame === 0 && !document.hidden) frame = requestAnimationFrame(paint);
  };
}

function mount(root: Element): void {
  teardown?.();
  teardown = null;
  onMessage = null;
  const page = root.querySelector("[data-page]");
  ensureSocket(page?.getAttribute("data-live-path") ?? "");
  const mode = page?.getAttribute("data-mode") ?? "static";
  if (!page || mode === "static") return;

  const list = page.querySelector<HTMLElement>('[data-stream="lands"]');
  const landTpl = page.querySelector<HTMLTemplateElement>('template[data-tpl="land"]');
  const moreTpl = page.querySelector<HTMLTemplateElement>('template[data-tpl="more"]');
  const seen = new Set<string>();
  list?.querySelectorAll("[data-id]").forEach((r) => seen.add(r.getAttribute("data-id") ?? ""));
  let newest = 0;
  list?.querySelectorAll("time[data-ms]").forEach((t) => (newest = Math.max(newest, Number(t.getAttribute("data-ms")))));
  const liveFeed: Feed<LandEvent> | null =
    list && landTpl
      ? feed<LandEvent>({
          list,
          rowsMax: FEED_ROWS_MAX,
          render: (land) => renderLand(landTpl, land, mode === "hub"),
          more: moreTpl ? (n) => stamp(moreTpl, { count: "+" + n, label: n === 1 ? "more land" : "more lands" }) : undefined,
        })
      : null;
  const pushLands = (items: LandEvent[], more: number, after = 0) => {
    if (!liveFeed) return;
    const fresh = items.filter((l) => {
      if (l.time < after || seen.has(l.id)) return false;
      seen.add(l.id);
      if (seen.size > FEED_ROWS_MAX * 4) seen.delete(seen.values().next().value as string);
      return true;
    });
    if (fresh.length > 0 || more > 0) {
      list?.querySelector("[data-empty]")?.remove();
      liveFeed.push(fresh, more);
    }
  };
  const seed = JSON.parse(page.getAttribute("data-series") ?? "{}");
  let paint: (msg?: LiveMessage) => void;
  let take: (item: LiveItem, now: number) => void;

  if (mode === "repo") {
    const landsR = series(SERIES_SECONDS, seed.lands ?? []);
    const rebasedR = series(SERIES_SECONDS, seed.rebased ?? []);
    const conflictsR = series(SERIES_SECONDS, seed.conflicts ?? []);
    const heat = laneHeat(page);
    paint = (msg) => {
      const now = Date.now();
      const lpm = landsR.rate(now, 60);
      fill(page, {
        rate: rate(landsR.rate(now, 5)),
        spark: { values: landsR.values(now) },
        agents: msg?.agents === undefined ? undefined : String(msg.agents),
        rebased: lpm > 0 ? Math.round((rebasedR.rate(now, 60) / lpm) * 100) + "%" : "0%",
        conflicts: String(Math.round(conflictsR.rate(now, 60) * 60)),
      });
      heat?.(msg?.lanes);
    };
    take = (item, now) => {
      landsR.add(lands(item), now);
      rebasedR.add(item.stats?.rebased ?? 0, now);
      conflictsR.add(item.stats?.conflicts ?? 0, now);
      for (const [ref, hash] of Object.entries(item.heads)) {
        const el = page.querySelector('[data-ref-head="' + CSS.escape(ref) + '"]');
        if (el) el.textContent = hash.slice(0, 8);
      }
    };
  } else {
    const globalR = series(SERIES_SECONDS, Array.isArray(seed) ? seed : []);
    const reposList = page.querySelector<HTMLElement>('[data-stream="repos"]');
    const repoTpl = page.querySelector<HTMLTemplateElement>('template[data-tpl="repo"]');
    const totals = new Map<string, number>();
    const upsert = (r: RepoRecord, create: boolean) => {
      totals.set(r.name, r.lands);
      if (!reposList) return;
      const rates = r.rates ?? [];
      const vals = {
        name: r.name,
        lands: plural(r.lands, "land"),
        rate: rate(rates[rates.length - 1] ?? 0),
        spark: { values: rates },
        time: r.updated > 0 ? { ms: r.updated } : undefined,
        last: r.last ? r.last.author + ": " + firstLine(r.last.message) : "",
      };
      let card = reposList.querySelector<HTMLElement>('[data-key="' + CSS.escape(r.name) + '"]');
      if (card) fill(card, vals);
      else if (create && repoTpl) {
        card = stamp(repoTpl, vals);
        card.setAttribute("data-key", r.name);
        card.querySelector("a")?.setAttribute("href", "/" + r.name);
        reposList.querySelector("[data-empty]")?.remove();
        reposList.prepend(card);
      }
      if (card && create) flash(card);
    };
    paint = (msg) => {
      msg?.repos?.forEach((r) => upsert(r, msg.type === "lands"));
      const now = Date.now();
      let sum = 0;
      for (const n of totals.values()) sum += n;
      fill(page, { repos: String(totals.size), lands: sum.toLocaleString("en-US"), rate: rate(globalR.rate(now, 5)), spark: { values: globalR.values(now) } });
    };
    take = (item, now) => globalR.add(lands(item), now);
  }

  const decay = setInterval(() => paint(), 1_000);
  onMessage = (msg) => {
    const now = Date.now();
    if (msg.type === "hello") pushLands(msg.feed ?? [], 0, newest);
    for (const item of msg.items ?? []) {
      take(item, now);
      pushLands(item.lands, item.more);
    }
    paint(msg);
  };
  const prev = teardown as (() => void) | null;
  teardown = () => {
    clearInterval(decay);
    liveFeed?.destroy();
    prev?.();
  };
}

const PREFETCH_LINKS_MAX = 8;

ticker(document, 15_000);
const app = document.getElementById("app");
const nav = instant({
  root: "#app",
  entriesMax: 32,
  freshMs: 60_000,
  hoverMs: 65,
  accept: (url) => !/^\/(api|v1|assets)\//.test(url.pathname),
  onSwap: (root) => {
    mount(root);
    prefetchNav();
  },
});

function prefetchNav(): void {
  const idle = window.requestIdleCallback ?? ((run: () => void) => setTimeout(run, 200));
  idle(() => {
    const seen = new Set<string>([location.pathname]);
    for (const link of document.querySelectorAll<HTMLAnchorElement>("nav a[href^='/'], header a[href^='/']")) {
      const url = new URL(link.href, location.href);
      if (seen.has(url.pathname) || /^\/(api|v1|assets)\//.test(url.pathname)) continue;
      seen.add(url.pathname);
      nav.prefetch(url.href);
      if (seen.size > PREFETCH_LINKS_MAX) break;
    }
  });
}

if (app) mount(app);
prefetchNav();
