interface Path {
  path: string;
  op: string;
}

interface LandEvent {
  id: string;
  author: string;
  message: string;
  time: number;
  files: number;
  paths: Path[];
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
  repoCount?: number;
  landsTotal?: number;
  feed?: LandEvent[];
  items?: LiveItem[];
  agents?: number;
  lanes?: Record<string, number> | number[];
}

interface Item {
  text: string;
  deleted?: boolean;
}

type Value = string | undefined | { text?: string; href?: string; tone?: string; hidden?: boolean; ms?: number; values?: number[]; items?: Item[] };

interface Page {
  html: string;
  title: string;
}

const FEED_ROWS_MAX = 80;
const HUB_CARDS_MAX = 48;
const SERIES_SECONDS = 61;
const HEAT_TAU_MS = 5000;
const HEAT_FLOOR = 0.08;
const HEAT_PAINT_MS = 250;
const PING_MS = 25_000;
const RETRY_MIN_MS = 300;
const RETRY_MAX_MS = 8_000;
const TICK_MS = 15_000;
const SPARK_WIDTH = 120;
const SPARK_HEIGHT = 24;
const NAV_ENTRIES_MAX = 32;
const NAV_FRESH_MS = 60_000;
const HOVER_MS = 65;
const PREFETCH_LINKS_MAX = 8;
const FRAGMENT_HEADER = "x-nds-fragment";
const SKIP = /^\/(api|v1|assets)\//;
const app = document.getElementById("app");

const doc = document;
const now = Date.now;
const $ = <E extends Element = HTMLElement>(root: ParentNode, selector: string) => root.querySelector<E>(selector);
const $$ = <E extends Element = HTMLElement>(root: ParentNode, selector: string) => root.querySelectorAll<E>(selector);
const frame = requestAnimationFrame;
const unframe = cancelAnimationFrame;
const firstLine = (s: string) => s.split("\n", 1)[0].trim() || "(no message)";
const countOf = (item: LiveItem) => (item.stats ? item.stats.lands : item.lands.length + item.more);
const fmt = (n: number) => n.toLocaleString("en-US");
const plural = (n: number, noun: string) => fmt(n) + " " + noun + (n === 1 ? "" : "s");
const rate = (s: number) => (s <= 0 ? "idle" : (s < 10 ? s.toFixed(1) : fmt(Math.round(s))) + "/s");

function ago(ms: number, at: number): string {
  let n = Math.max(0, Math.round((at - ms) / 1000));
  if (n < 5) return "now";
  if (n < 60) return n + "s";
  if ((n = Math.round(n / 60)) < 60) return n + "m";
  if ((n = Math.round(n / 60)) < 48) return n + "h";
  return (n = Math.round(n / 24)) < 60 ? n + "d" : new Date(ms).toISOString().slice(0, 10);
}

function sparkPath(values: number[]): string {
  if (values.length < 2) return "";
  const top = Math.max(...values);
  const step = SPARK_WIDTH / (values.length - 1);
  return "M" + values.map((v, i) => (i * step).toFixed(1) + "," + (top === 0 ? SPARK_HEIGHT : SPARK_HEIGHT - (v / top) * (SPARK_HEIGHT - 2)).toFixed(1)).join("L");
}

function fill(root: Element, values: Record<string, Value>): void {
  for (const slot in values) {
    const v = values[slot];
    const selector = '[data-slot="' + slot + '"]';
    const el = root.matches(selector) ? root : $(root, selector);
    if (v === undefined || !el) continue;
    if (typeof v !== "object") {
      el.textContent = v;
      continue;
    }
    if (v.values) {
      const [area, line] = $$(el, "path");
      const d = sparkPath(v.values);
      area?.setAttribute("d", d && d + "L" + SPARK_WIDTH + "," + SPARK_HEIGHT + "L0," + SPARK_HEIGHT + "Z");
      line?.setAttribute("d", d);
    }
    if (v.ms !== undefined) {
      el.setAttribute("data-ms", "" + v.ms);
      el.setAttribute("datetime", new Date(v.ms).toISOString());
      el.textContent = ago(v.ms, now());
    }
    if (v.items) {
      const model = el.firstElementChild!;
      el.replaceChildren(
        ...v.items.map((item) => {
          const child = model.cloneNode() as Element;
          child.textContent = item.text;
          child.toggleAttribute("data-deleted", !!item.deleted);
          return child;
        }),
      );
    }
    if (v.text !== undefined) el.textContent = v.text;
    if (v.href !== undefined) el.setAttribute("href", v.href);
    if (v.tone !== undefined) el.setAttribute("data-tone", v.tone);
    if (v.hidden !== undefined) (el as HTMLElement).hidden = v.hidden;
  }
}

function stamp(tpl: HTMLTemplateElement, values: Record<string, Value>): HTMLElement {
  const el = tpl.content.firstElementChild!.cloneNode(true) as HTMLElement;
  fill(el, values);
  return el;
}

function flash(el: Element): void {
  el.setAttribute("data-fresh", "");
  frame(() => frame(() => el.removeAttribute("data-fresh")));
}

function series(seed: number[]) {
  const counts = new Map<number, number>();
  const head = Math.floor(now() / 1000);
  seed.slice(-SERIES_SECONDS).forEach((v, i, all) => counts.set(head - all.length + 1 + i, v));
  return {
    add(count: number, ms: number) {
      const second = Math.floor(ms / 1000);
      counts.set(second, (counts.get(second) ?? 0) + count);
    },
    values(ms: number) {
      const second = Math.floor(ms / 1000);
      const out: number[] = [];
      for (let n = SERIES_SECONDS - 1; n >= 1; n--) out.push(counts.get(second - n) ?? 0);
      for (const key of counts.keys()) if (key <= second - SERIES_SECONDS) counts.delete(key);
      return out;
    },
  };
}

const perSecond = (values: number[], window: number) => values.slice(-window).reduce((sum, v) => sum + v, 0) / window;

let socketPath = "";
let socket: WebSocket | null = null;
let socketState = "connecting";
let retryMs = RETRY_MIN_MS;
let onMessage: ((msg: LiveMessage) => void) | null = null;
let teardown: (() => void) | null = null;

const addTeardown = (run: () => void) => {
  const prev = teardown;
  teardown = () => {
    run();
    prev?.();
  };
};

function showState(state: string): void {
  socketState = state;
  for (const dot of $$(doc, "[data-live]")) {
    dot.setAttribute("data-state", state);
    dot.setAttribute("title", state === "closed" ? "reconnecting" : "live");
  }
}

function open(path: string): void {
  if (path !== socketPath) return;
  const ws = new WebSocket(new URL(path, location.href.replace(/^http/, "ws")));
  socket = ws;
  let ping: ReturnType<typeof setInterval>;
  ws.onopen = () => {
    retryMs = RETRY_MIN_MS;
    showState("open");
    ping = setInterval(() => ws.send("ping"), PING_MS);
  };
  ws.onmessage = (event) => {
    if (event.data === "pong") return;
    showState("beat");
    setTimeout(() => socket === ws && showState("open"), 120);
    onMessage?.(JSON.parse(event.data));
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

function renderLand(tpl: HTMLTemplateElement, land: LandEvent, showRepo: boolean): HTMLElement {
  const items: Item[] = land.paths.map((p) => ({ deleted: p.op === "delete", text: p.path }));
  const extra = land.files - land.paths.length;
  if (extra > 0) items.push({ text: "+" + extra });
  return stamp(tpl, {
    repo: showRepo ? { href: "/" + land.repo, text: land.repo } : undefined,
    ref: land.ref,
    message: { href: "/" + land.repo + "/changeset/" + land.id, text: firstLine(land.message) },
    author: land.author,
    files: plural(land.files, "file"),
    mode: { text: land.rebased ? "rebased" : "fast-forward", tone: land.rebased ? "accent" : "agent" },
    rounds: { hidden: land.attempts < 2, text: land.attempts + " rounds" },
    time: { ms: land.time },
    paths: { items },
  });
}

function feed(list: HTMLElement, render: (land: LandEvent) => HTMLElement, more?: (n: number) => HTMLElement) {
  let queued: LandEvent[] = [];
  let dropped = 0;
  let pending = 0;
  const draw = () => {
    pending = 0;
    if (doc.hidden) return;
    const items = queued;
    const extra = dropped + Math.max(0, items.length - FEED_ROWS_MAX);
    queued = [];
    dropped = 0;
    const rows = items.slice(-FEED_ROWS_MAX).map(render).reverse();
    if (extra > 0 && more) rows.push(more(extra));
    rows.forEach(flash);
    list.prepend(...rows);
    while (list.children.length > FEED_ROWS_MAX) list.lastElementChild!.remove();
  };
  const schedule = () => {
    if (!pending && !doc.hidden) pending = frame(draw);
  };
  doc.onvisibilitychange = schedule;
  addTeardown(() => {
    unframe(pending);
    doc.onvisibilitychange = null;
  });
  return (items: LandEvent[], count: number) => {
    queued.push(...items);
    dropped += count;
    if (queued.length > FEED_ROWS_MAX) {
      dropped += queued.length - FEED_ROWS_MAX;
      queued = queued.slice(-FEED_ROWS_MAX);
    }
    schedule();
  };
}

function laneHeat(page: Element): ((lanes: LiveMessage["lanes"]) => void) | null {
  const strip = $(page, "[data-heat]");
  if (!strip) return null;
  const cells = [...strip.children] as HTMLElement[];
  const seed: number[] = JSON.parse(strip.getAttribute("data-heat") ?? "[]");
  const heat = cells.map((_, i) => seed[i] ?? 0);
  let at = now();
  let pending = 0;
  const paint = () => {
    pending = 0;
    const t = now();
    const factor = Math.exp((at - t) / HEAT_TAU_MS);
    at = t;
    let max = 1;
    for (let i = 0; i < heat.length; i++) max = Math.max(max, (heat[i] *= factor));
    cells.forEach((cell, i) => (cell.style.opacity = (HEAT_FLOOR + ((1 - HEAT_FLOOR) * heat[i]) / max).toFixed(2)));
  };
  const timer = setInterval(paint, HEAT_PAINT_MS);
  addTeardown(() => {
    clearInterval(timer);
    unframe(pending);
  });
  return (lanes) => {
    if (!lanes || Array.isArray(lanes)) return;
    for (const lane in lanes) if (+lane < heat.length) heat[+lane] += lanes[lane];
    if (!pending && !doc.hidden) pending = frame(paint);
  };
}

function mount(root: Element): void {
  teardown?.();
  teardown = null;
  onMessage = null;
  const page = $(root, "[data-page]");
  const attr = (name: string) => page?.getAttribute(name);
  ensureSocket(attr("data-live-path") ?? "");
  const mode = attr("data-mode") ?? "static";
  if (!page || mode === "static") return;

  const list = $(page, '[data-stream="lands"]');
  const landTpl = $<HTMLTemplateElement>(page, 'template[data-tpl="land"]');
  const moreTpl = $<HTMLTemplateElement>(page, 'template[data-tpl="more"]');
  const seen = new Set<string>();
  let newest = 0;
  if (list) {
    $$(list, '[data-slot="message"]').forEach((a) => seen.add(a.getAttribute("href")!.split("/").pop()!));
    $$(list, "time[data-ms]").forEach((t) => (newest = Math.max(newest, +t.getAttribute("data-ms")!)));
  }
  const push =
    list && landTpl
      ? feed(list, (land) => renderLand(landTpl, land, mode === "hub"), moreTpl ? (n) => stamp(moreTpl, { count: "+" + n, label: "more land" + (n === 1 ? "" : "s") }) : undefined)
      : null;
  const pushLands = (items: LandEvent[], more: number, after = 0) => {
    if (!push) return;
    const fresh = items.filter((l) => {
      if (l.time < after || seen.has(l.id)) return false;
      seen.add(l.id);
      if (seen.size > FEED_ROWS_MAX * 4) seen.delete(seen.values().next().value!);
      return true;
    });
    if (fresh.length || more) {
      $(list!, "[data-empty]")?.remove();
      push(fresh, more);
    }
  };
  const seed = JSON.parse(attr("data-series") ?? "{}");
  let paint: (msg?: LiveMessage) => void;
  let take: (item: LiveItem, t: number) => void;

  if (mode === "repo") {
    const landsR = series(seed.lands ?? []);
    const rebasedR = series(seed.rebased ?? []);
    const conflictsR = series(seed.conflicts ?? []);
    const heat = laneHeat(page);
    paint = (msg) => {
      const t = now();
      const values = landsR.values(t);
      const lpm = perSecond(values, 60);
      fill(page, {
        rate: rate(perSecond(values, 5)),
        spark: { values },
        agents: msg?.agents === undefined ? undefined : "" + msg.agents,
        rebased: (Math.round((perSecond(rebasedR.values(t), 60) / lpm) * 100) || 0) + "%",
        conflicts: "" + Math.round(perSecond(conflictsR.values(t), 60) * 60),
      });
      heat?.(msg?.lanes);
    };
    take = (item, t) => {
      landsR.add(countOf(item), t);
      rebasedR.add(item.stats?.rebased ?? 0, t);
      conflictsR.add(item.stats?.conflicts ?? 0, t);
      for (const ref in item.heads) {
        const el = $(page, '[data-ref-head="' + CSS.escape(ref) + '"]');
        if (el) el.textContent = item.heads[ref].slice(0, 8);
      }
    };
  } else {
    const globalR = series(Array.isArray(seed) ? seed : []);
    const reposList = $(page, '[data-stream="repos"]');
    const repoTpl = $<HTMLTemplateElement>(page, 'template[data-tpl="repo"]');
    let repoCount = 0;
    let landsTotal = 0;
    const upsert = (r: RepoRecord, create: boolean) => {
      if (!reposList) return;
      const rates = r.rates ?? [];
      const vals = {
        name: r.name,
        lands: plural(r.lands, "land"),
        rate: rate(rates.at(-1) || 0),
        spark: { values: rates },
        time: r.updated > 0 ? { ms: r.updated } : undefined,
        last: r.last ? r.last.author + ": " + firstLine(r.last.message) : "",
      };
      let card = $(reposList, '[data-key="' + CSS.escape(r.name) + '"]');
      if (card) fill(card, vals);
      else if (create && repoTpl) {
        card = stamp(repoTpl, vals);
        card.setAttribute("data-key", r.name);
        $(card, "a")?.setAttribute("href", "/" + r.name);
        $(reposList, "[data-empty]")?.remove();
        reposList.prepend(card);
        reposList.children[HUB_CARDS_MAX]?.remove();
      }
      if (card && create) flash(card);
    };
    paint = (msg) => {
      msg?.repos?.forEach((r) => upsert(r, msg.type === "lands"));
      repoCount = msg?.repoCount ?? repoCount;
      landsTotal = msg?.landsTotal ?? landsTotal;
      const values = globalR.values(now());
      fill(page, { repos: "" + repoCount, lands: fmt(landsTotal), rate: rate(perSecond(values, 5)), spark: { values } });
    };
    take = (item, t) => globalR.add(countOf(item), t);
  }

  const decay = setInterval(paint, 1_000);
  addTeardown(() => clearInterval(decay));
  onMessage = (msg) => {
    const t = now();
    if (msg.type === "hello") pushLands(msg.feed ?? [], 0, newest);
    for (const item of msg.items ?? []) {
      take(item, t);
      pushLands(item.lands, item.more);
    }
    paint(msg);
  };
}

const swappable = "setHTMLUnsafe" in Element.prototype;
const cache = new Map<string, { at: number; page: Promise<Page | null> }>();
let hover: ReturnType<typeof setTimeout> | undefined;
let generation = 0;

const load = (href: string): Promise<Page | null> =>
  fetch(href, { headers: { [FRAGMENT_HEADER]: "1" } })
    .then(async (response) => {
      const header = (name: string) => response.headers.get(name);
      if (!response.ok || !header("content-type")?.includes("text/html")) return null;
      const text = await response.text();
      return header(FRAGMENT_HEADER) === "1" ? { html: text, title: decodeURIComponent(header("x-nds-title") ?? "") } : null;
    })
    .catch(() => null);

function entry(href: string) {
  const name = href.split("#")[0];
  const held = cache.get(name);
  if (held && now() - held.at < NAV_FRESH_MS) return held;
  const fresh = { at: now(), page: load(name) };
  cache.delete(name);
  cache.set(name, fresh);
  while (cache.size > NAV_ENTRIES_MAX) cache.delete(cache.keys().next().value!);
  return fresh;
}

function eligible(event: Event): URL | null {
  const a = (event.target as Element).closest?.("a");
  if (!a || !swappable || a.target || a.hasAttribute("download") || a.getAttribute("data-instant") === "off") return null;
  const url = new URL(a.href);
  if (url.origin !== location.origin || (url.pathname === location.pathname && url.search === location.search && url.hash) || SKIP.test(url.pathname)) return null;
  return url;
}

async function go(href: string, push: boolean): Promise<void> {
  const current = ++generation;
  const root = app!;
  root.setAttribute("aria-busy", "true");
  const page = await entry(href).page;
  if (current !== generation) return;
  root.removeAttribute("aria-busy");
  if (!page) return location.assign(href);
  if (push) {
    history.replaceState({ ...history.state, scrollY }, "");
    history.pushState({ scrollY: 0 }, "", href);
  }
  const swap = () => {
    (root as Element & { setHTMLUnsafe(html: string): void }).setHTMLUnsafe(page.html);
    doc.title = page.title;
    const hash = new URL(href).hash;
    const target = hash && doc.getElementById(decodeURIComponent(hash.slice(1)));
    if (target) target.scrollIntoView();
    else scrollTo(0, +history.state?.scrollY || 0);
    mount(root);
    prefetchNav();
  };
  if (!matchMedia("(prefers-reduced-motion: reduce)").matches && doc.startViewTransition) doc.startViewTransition(swap);
  else swap();
}

function prefetchNav(): void {
  (window.requestIdleCallback ?? setTimeout)(() => {
    const seen = new Set<string>([location.pathname]);
    for (const link of $$<HTMLAnchorElement>(doc, "nav a[href^='/'], header a[href^='/']")) {
      if (seen.has(link.pathname)) continue;
      seen.add(link.pathname);
      entry(link.href);
      if (seen.size > PREFETCH_LINKS_MAX) break;
    }
  });
}

doc.onpointerdown = doc.ontouchstart = (event: Event) => {
  const url = eligible(event);
  if (url) entry(url.href);
};
setInterval(() => {
  const t = now();
  for (const el of $$(doc, "time[data-ms]")) el.textContent = ago(+el.getAttribute("data-ms")!, t);
}, TICK_MS);
doc.onpointerover = (event) => {
  const url = eligible(event);
  if (!url) return;
  clearTimeout(hover);
  hover = setTimeout(() => entry(url.href), HOVER_MS);
};
doc.onpointerout = () => clearTimeout(hover);
doc.onclick = (event) => {
  if (event.defaultPrevented || event.button || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
  const url = eligible(event);
  if (!url) return;
  event.preventDefault();
  void go(url.href, true);
};
onpopstate = () => swappable && void go(location.href, false);
history.scrollRestoration = "manual";
if (app) mount(app);
prefetchNav();
