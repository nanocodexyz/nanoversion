import { instant } from "nds/instant";
import { type Feed, type Item, type Socket, connect, feed, fill, flash, plural, rate, series, stamp, ticker } from "nds/live";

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
  stats?: { lands: number; rebased: number; conflicts: number; refused: number };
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
}

const FEED_ROWS_MAX = 80;
const SERIES_SECONDS = 61;

let socketPath = "";
let socket: Socket | null = null;
let onMessage: ((msg: LiveMessage) => void) | null = null;
let teardown: (() => void) | null = null;

const firstLine = (s: string) => s.split("\n", 1)[0].trim() || "(no message)";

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

function syncChrome(page: Element): void {
  const header = document.querySelector("header");
  const crumbsRaw = page.getAttribute("data-crumbs");
  if (header && crumbsRaw) {
    const crumbs = JSON.parse(crumbsRaw) as { href: string; label: string }[];
    const sample = header.querySelector("span:not([data-live])");
    const crumbCls = header.getAttribute("data-crumb-cls") ?? sample?.className ?? "";
    const sepCls = header.getAttribute("data-sep-cls") ?? sample?.firstElementChild?.className ?? "";
    if (crumbCls) header.setAttribute("data-crumb-cls", crumbCls);
    if (sepCls) header.setAttribute("data-sep-cls", sepCls);
    const brand = header.firstElementChild;
    const dot = header.querySelector("[data-live]");
    if (brand && dot) {
      for (const n of [...header.children]) if (n !== brand && n !== dot) n.remove();
      for (const c of crumbs) {
        const w = document.createElement("span");
        w.className = crumbCls;
        const s = document.createElement("span");
        s.setAttribute("aria-hidden", "true");
        s.className = sepCls;
        s.textContent = "/";
        const a = document.createElement("a");
        a.href = c.href;
        a.textContent = c.label;
        w.append(s, a);
        header.insertBefore(w, dot);
      }
    }
  }
  const nav = document.querySelector("nav");
  if (!nav) return;
  const navRaw = page.getAttribute("data-nav");
  if (!navRaw) {
    nav.hidden = true;
    return;
  }
  const state = JSON.parse(navRaw) as { current: string; items: { href: string; label: string }[] };
  const tabCls = nav.getAttribute("data-tab-cls") ?? nav.firstElementChild?.className ?? "";
  if (tabCls) nav.setAttribute("data-tab-cls", tabCls);
  nav.hidden = false;
  nav.replaceChildren(
    ...state.items.map((item) => {
      const a = document.createElement("a");
      a.href = item.href;
      a.className = tabCls;
      const cur = item.href === state.current;
      a.setAttribute("data-current", String(cur));
      if (cur) a.setAttribute("aria-current", "page");
      a.textContent = item.label;
      return a;
    }),
  );
}

function ensureSocket(path: string): void {
  if (path === socketPath) return;
  socket?.close();
  socket = null;
  socketPath = path;
  if (!path) return;
  socket = connect({ path, pingMs: 25_000, retryMinMs: 300, retryMaxMs: 8_000, onMessage: (raw) => onMessage?.(raw as LiveMessage) });
}

function mount(root: Element): void {
  teardown?.();
  teardown = null;
  onMessage = null;
  const page = root.querySelector("[data-page]");
  if (!page) {
    ensureSocket("");
    return;
  }
  syncChrome(page);
  const mode = page.getAttribute("data-mode") ?? "static";
  ensureSocket(page.getAttribute("data-live-path") ?? "");
  if (mode === "static") return;

  const list = page.querySelector<HTMLElement>('[data-stream="lands"]');
  const landTpl = page.querySelector<HTMLTemplateElement>('template[data-tpl="land"]');
  const moreTpl = page.querySelector<HTMLTemplateElement>('template[data-tpl="more"]');
  const seen = new Set<string>();
  list?.querySelectorAll("[data-id]").forEach((r) => seen.add(r.getAttribute("data-id") ?? ""));
  const liveFeed: Feed<LandEvent> | null =
    list && landTpl
      ? feed<LandEvent>({
          list,
          rowsMax: FEED_ROWS_MAX,
          render: (land) => renderLand(landTpl, land, mode === "hub"),
          more: moreTpl ? (n) => stamp(moreTpl, { count: "+" + n, label: n === 1 ? "more land" : "more lands" }) : undefined,
        })
      : null;

  const pushLands = (lands: LandEvent[], more: number) => {
    if (!liveFeed) return;
    const fresh = lands.filter((l) => {
      if (seen.has(l.id)) return false;
      seen.add(l.id);
      if (seen.size > FEED_ROWS_MAX * 4) seen.delete(seen.values().next().value as string);
      return true;
    });
    if (fresh.length > 0 || more > 0) {
      list?.querySelector("[data-empty]")?.remove();
      liveFeed.push(fresh, more);
    }
  };

  if (mode === "repo") {
    const seed = JSON.parse(page.getAttribute("data-series") ?? "{}") as { lands?: number[]; rebased?: number[]; conflicts?: number[] };
    const landsR = series(SERIES_SECONDS, seed.lands ?? []);
    const rebasedR = series(SERIES_SECONDS, seed.rebased ?? []);
    const conflictsR = series(SERIES_SECONDS, seed.conflicts ?? []);
    const paint = (agents?: number) => {
      const now = Date.now();
      const lpm = Math.round(landsR.rate(now, 60) * 60);
      const rpm = Math.round(rebasedR.rate(now, 60) * 60);
      fill(page, {
        rate: rate(landsR.rate(now, 5)),
        spark: { values: landsR.values(now) },
        agents: agents === undefined ? undefined : String(agents),
        rebased: lpm > 0 ? Math.round((rpm / lpm) * 100) + "%" : "0%",
        conflicts: String(Math.round(conflictsR.rate(now, 60) * 60)),
      });
    };
    const decay = setInterval(() => paint(), 1_000);
    onMessage = (msg) => {
      const now = Date.now();
      if (msg.type === "hello") {
        if (msg.feed) pushLands(msg.feed, 0);
        paint(msg.agents);
        return;
      }
      for (const item of msg.items ?? []) {
        const s = item.stats;
        landsR.add(s ? s.lands : item.lands.length + item.more, now);
        if (s) {
          rebasedR.add(s.rebased, now);
          conflictsR.add(s.conflicts, now);
        }
        pushLands(item.lands, item.more);
        for (const [ref, hash] of Object.entries(item.heads)) {
          const el = page.querySelector('[data-ref-head="' + CSS.escape(ref) + '"]');
          if (el) el.textContent = hash.slice(0, 8);
        }
      }
      paint(msg.agents);
    };
    teardown = () => {
      clearInterval(decay);
      liveFeed?.destroy();
    };
    return;
  }

  const globalR = series(SERIES_SECONDS, JSON.parse(page.getAttribute("data-series") ?? "[]") as number[]);
  const reposList = page.querySelector<HTMLElement>('[data-stream="repos"]');
  const repoTpl = page.querySelector<HTMLTemplateElement>('template[data-tpl="repo"]');
  const totals = new Map<string, number>();
  reposList?.querySelectorAll("[data-key]").forEach((c) => totals.set(c.getAttribute("data-key")!, Number(c.getAttribute("data-lands") ?? "0")));
  const paintHub = () => {
    const now = Date.now();
    let sum = 0;
    for (const n of totals.values()) sum += n;
    fill(page, { repos: String(totals.size), lands: sum.toLocaleString("en-US"), rate: rate(globalR.rate(now, 5)), spark: { values: globalR.values(now) } });
  };
  const upsertRepo = (r: RepoRecord) => {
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
    if (!card && repoTpl) {
      card = stamp(repoTpl, vals);
      card.setAttribute("data-key", r.name);
      card.querySelector("a")?.setAttribute("href", "/" + r.name);
      reposList.querySelector("[data-empty]")?.remove();
      reposList.prepend(card);
    } else if (card) {
      fill(card, vals);
    }
    if (card) {
      card.setAttribute("data-lands", String(r.lands));
      flash(card);
    }
  };
  const decay = setInterval(paintHub, 1_000);
  onMessage = (msg) => {
    const now = Date.now();
    if (msg.type === "hello") {
      msg.repos?.forEach(upsertRepo);
      if (msg.feed) pushLands(msg.feed, 0);
      paintHub();
      return;
    }
    for (const item of msg.items ?? []) {
      globalR.add(item.stats ? item.stats.lands : item.lands.length + item.more, now);
      pushLands(item.lands, item.more);
    }
    msg.repos?.forEach(upsertRepo);
    paintHub();
  };
  teardown = () => {
    clearInterval(decay);
    liveFeed?.destroy();
  };
}

ticker(document, 15_000);
const viewRoot = document.getElementById("view");
if (viewRoot) mount(viewRoot);
instant({
  root: "#view",
  entriesMax: 32,
  freshMs: 15_000,
  hoverMs: 65,
  accept: (url) => !/^\/(api|v1|assets)\//.test(url.pathname),
  onSwap: mount,
});
