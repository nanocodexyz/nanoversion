import { type DiffFile, type LandEvent, type LiveItem, type RepoRecord, type Summary, api, isBinary, text } from "./api";
import { ago, avatar, bytes, clear, encodePath, errorBox, firstLine, h, refreshTimes, short, spinner, timeEl } from "./dom";
import { Live, type LiveMessage, Rate } from "./live";
import type { TreeHandle } from "./tree";

const loadCode = () => import("./code");
const loadTree = () => import("./tree");
const loadMarkdown = () => import("./markdown");

const HEX = /^[0-9a-f]{64}$/;
const VIEWS = new Set(["tree", "blob", "blame", "history", "commits", "changeset", "refs", "activity"]);
const FEED_ROWS_MAX = 120;
const LOG_PAGE = 30;
const BLOB_RENDER_BYTES_MAX = 1024 * 1024;
const DIFF_RENDER_BYTES_MAX = 512 * 1024;
const STATUS_HOLD_MS = 8000;
const IMAGE = /\.(png|jpe?g|gif|webp|avif|ico|bmp)$/i;
const MARKDOWN = /\.(md|markdown|mdx)$/i;
const README = /^readme(\.(md|markdown|txt|rst))?$/i;

interface Page {
  signal: AbortSignal;
  cleanup: (() => void)[];
}

interface Resolved {
  ref: string | null;
  id: string;
  path: string;
  rev: string;
}

const crumbs = document.getElementById("crumbs")!;
const dot = document.getElementById("dot")!;
const tabs = document.getElementById("tabs")!;
const view = document.getElementById("view")!;

let current: Page | null = null;
let repoLive: { repo: string; live: Live } | null = null;
let globalLive: Live | null = null;
const landsById = new Map<string, LandEvent>();
const LANDS_BY_ID_MAX = 2000;

function remember(lands: LandEvent[]): void {
  for (const land of lands) {
    if (landsById.size >= LANDS_BY_ID_MAX) landsById.delete(landsById.keys().next().value as string);
    landsById.set(land.id, land);
  }
}

function link(href: string, ...children: (Node | string)[]): HTMLAnchorElement {
  return h("a", { href }, ...children);
}

function revUrl(repo: string, kind: string, rev: string, path: string): string {
  return "/" + repo + "/" + kind + "/" + encodePath(rev) + (path ? "/" + encodePath(path) : "");
}

function changesetUrl(repo: string, id: string): string {
  return "/" + repo + "/changeset/" + id;
}

function navigate(to: string, replace = false): void {
  if (replace) history.replaceState(null, "", to);
  else history.pushState(null, "", to);
  void render();
  if (!replace) scrollTo(0, 0);
}

document.addEventListener("click", (event) => {
  const anchor = (event.target as Element | null)?.closest?.("a");
  if (!anchor || anchor.target || anchor.hasAttribute("download") || event.defaultPrevented) return;
  if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
  const url = new URL(anchor.href, location.href);
  if (url.origin !== location.origin || url.pathname.startsWith("/api/") || url.pathname.includes("/v1/")) return;
  if (url.pathname === location.pathname && url.hash) return;
  event.preventDefault();
  navigate(url.pathname + url.search + url.hash);
});
addEventListener("popstate", () => void render());
setInterval(() => refreshTimes(), 15000);

function pulse(): void {
  dot.classList.remove("pulse");
  void dot.offsetWidth;
  dot.classList.add("pulse");
}

function watchStatus(page: Page, live: Live): void {
  const off = live.onStatus((open) => {
    dot.classList.toggle("on", open);
    dot.title = open ? "live" : "reconnecting";
  });
  const offMessage = live.on(() => pulse());
  page.cleanup.push(off, offMessage);
}

function repoSocket(repo: string): Live {
  if (repoLive?.repo === repo) return repoLive.live;
  repoLive?.live.close();
  repoLive = { repo, live: new Live("/api/r/" + repo + "/live") };
  repoLive.live.on((message) => {
    if (message.type === "hello") remember(message.feed);
    else for (const item of message.items) remember(item.lands);
  });
  return repoLive.live;
}

function onItems(page: Page, live: Live, repo: string | null, handler: (item: LiveItem) => void): void {
  page.cleanup.push(
    live.on((message) => {
      if (message.type !== "lands" || page.signal.aborted) return;
      for (const item of message.items) if (repo === null || item.repo === repo) handler(item);
    }),
  );
}

function follow(page: Page, repo: string, resolved: Resolved, onMove: (id: string, item: LiveItem) => void): void {
  if (resolved.ref === null) return;
  const ref = resolved.ref;
  let head = resolved.id;
  onItems(page, repoSocket(repo), repo, (item) => {
    const next = item.heads[ref];
    if (!next || next === head) return;
    head = next;
    resolved.id = next;
    onMove(next, item);
  });
}

const refsHeld = new Map<string, Promise<{ name: string; id: string }[]>>();

function refsOf(repo: string, fresh = false): Promise<{ name: string; id: string }[]> {
  let held = refsHeld.get(repo);
  if (!held || fresh) {
    held = api.refs(repo).then((answer) => answer.refs.filter((ref) => !ref.name.startsWith("nv/")));
    refsHeld.set(repo, held);
    held.catch(() => refsHeld.delete(repo));
  }
  return held;
}

async function defaultRef(repo: string): Promise<{ name: string; id: string } | null> {
  const refs = await refsOf(repo, true);
  return refs.find((ref) => ref.name === "main") ?? refs.find((ref) => ref.name === "master") ?? refs[0] ?? null;
}

async function resolve(repo: string, rest: string[]): Promise<Resolved | null> {
  if (rest.length === 0) {
    const ref = await defaultRef(repo);
    return ref === null ? null : { ref: ref.name, id: ref.id, path: "", rev: ref.name };
  }
  if (HEX.test(rest[0])) return { ref: null, id: rest[0], path: rest.slice(1).join("/"), rev: rest[0] };
  const refs = await refsOf(repo, true);
  const sorted = [...refs].sort((left, right) => right.name.length - left.name.length);
  for (const ref of sorted) {
    const parts = ref.name.split("/");
    if (parts.every((part, index) => rest[index] === part)) return { ref: ref.name, id: ref.id, path: rest.slice(parts.length).join("/"), rev: ref.name };
  }
  throw new Error("no ref or changeset named " + rest[0]);
}

function setCrumbs(repo: string | null, extra: (Node | string)[] = []): void {
  clear(crumbs, repo ? [h("span", { class: "sep" }, "/"), link("/" + repo, repo), ...extra] : []);
}

function setTabs(repo: string | null, active: string, ref = "main"): void {
  if (!repo) {
    tabs.hidden = true;
    return;
  }
  tabs.hidden = false;
  const items: [string, string, string][] = [
    ["code", "Code", "/" + repo],
    ["commits", "Changesets", "/" + repo + "/commits/" + encodePath(ref)],
    ["activity", "Live", "/" + repo + "/activity"],
    ["refs", "Refs", "/" + repo + "/refs"],
  ];
  clear(
    tabs,
    items.map(([key, label, href]) => h("a", { href, class: key === active ? "tab active" : "tab", "aria-current": key === active ? "page" : null }, label)),
  );
}

async function render(): Promise<void> {
  if (current) {
    for (const cleanup of current.cleanup) {
      try {
        cleanup();
      } catch {}
    }
  }
  const abort = new AbortController();
  const page: Page = { signal: abort.signal, cleanup: [() => abort.abort()] };
  current = page;
  const parts = location.pathname.split("/").filter(Boolean).map(decodeURIComponent);
  clear(view, spinner());
  try {
    if (parts.length === 0) {
      document.title = "nanoversion";
      setCrumbs(null);
      setTabs(null, "");
      await home(page);
      return;
    }
    const repo = parts[0];
    const kind = parts.length === 1 ? "tree" : parts[1];
    const rest = parts.slice(2);
    if (!VIEWS.has(kind)) throw new Error("no page " + kind);
    document.title = repo + " · nanoversion";
    watchStatus(page, repoSocket(repo));
    if (kind === "tree") await treePage(page, repo, rest);
    else if (kind === "blob") await blobPage(page, repo, rest);
    else if (kind === "blame") await blamePage(page, repo, rest);
    else if (kind === "history") await historyPage(page, repo, rest);
    else if (kind === "commits") await commitsPage(page, repo, rest);
    else if (kind === "changeset") await changesetPage(page, repo, rest[0] ?? "");
    else if (kind === "refs") await refsPage(page, repo);
    else if (kind === "activity") await activityPage(page, repo);
  } catch (error) {
    if (!page.signal.aborted) clear(view, errorBox(error));
  }
}

function landRow(land: LandEvent, showRepo: boolean): HTMLElement {
  const files = land.paths.map((entry) => h("span", { class: entry.op === "delete" ? "path del" : "path" }, entry.path));
  if (land.files > land.paths.length) files.push(h("span", { class: "path more" }, "+" + (land.files - land.paths.length)));
  return h(
    "li",
    { class: "land fresh" },
    avatar(land.author),
    h(
      "div",
      { class: "body" },
      h(
        "div",
        { class: "line1" },
        showRepo ? h("a", { class: "repo", href: "/" + land.repo }, land.repo) : null,
        h("span", { class: "ref" }, land.ref),
        link(changesetUrl(land.repo, land.id), firstLine(land.message)),
      ),
      h(
        "div",
        { class: "line2" },
        h("span", { class: "author" }, land.author),
        h("span", { class: "count" }, land.files + (land.files === 1 ? " file" : " files")),
        land.rebased ? h("span", { class: "badge rebased", title: "rebased onto " + short(land.previous) + " by the server" }, "rebased") : h("span", { class: "badge ff" }, "fast-forward"),
        land.attempts > 1 ? h("span", { class: "badge" }, land.attempts + " rounds") : null,
        timeEl(land.time),
      ),
      h("div", { class: "files" }, files),
    ),
  );
}

function moreRow(count: number, repo: string | null): HTMLElement {
  return h("li", { class: "land more fresh" }, h("span", { class: "plus" }, "+" + count), h("span", null, " more " + (count === 1 ? "land" : "lands") + (repo ? " on " + repo : "") + " in this burst"));
}

function trimList(list: HTMLElement): void {
  while (list.children.length > FEED_ROWS_MAX) list.lastElementChild?.remove();
}

function prependItem(list: HTMLElement, item: LiveItem, showRepo: boolean): number {
  const rows: HTMLElement[] = [];
  if (item.more > 0) rows.push(moreRow(item.more, showRepo ? item.repo : null));
  for (const land of item.lands) rows.unshift(landRow(land, showRepo));
  list.prepend(...rows);
  trimList(list);
  return item.lands.length + item.more;
}

function feedSection(page: Page, title: string, rate: Rate): { section: HTMLElement; list: HTMLElement; meter: HTMLElement } {
  const meter = h("span", { class: "rate" }, "");
  const list = h("ol", { class: "feed" });
  const section = h("section", { class: "panel feed-panel" }, h("h2", null, h("span", { class: "live-dot" }), title, meter), list);
  const tick = () => {
    const value = rate.perSecond();
    meter.textContent = value > 0 ? value.toFixed(value < 10 ? 1 : 0) + " lands/s" : "";
  };
  const timer = setInterval(tick, 1000);
  page.cleanup.push(() => clearInterval(timer));
  return { section, list, meter };
}

async function home(page: Page): Promise<void> {
  globalLive ??= new Live("/api/live");
  watchStatus(page, globalLive);
  const repos = new Map<string, RepoRecord>();
  const cards = h("ul", { class: "cards" });
  const count = h("span", { class: "count" });
  const rate = new Rate();
  const feed = feedSection(page, "Live across repos", rate);
  const empty = h(
    "div",
    { class: "empty" },
    h("p", null, "No repositories yet. Push one:"),
    h("pre", null, "nv write --server " + location.origin + "/my-repo --ref main -m seed < edits\nnv clone " + location.origin + "/my-repo"),
  );
  const cardOf = (record: RepoRecord): HTMLElement => {
    const head = record.heads.main ?? Object.values(record.heads)[0];
    return h(
      "li",
      { "data-repo": record.name },
      h(
        "a",
        { class: "card", href: "/" + record.name },
        h("div", { class: "name" }, record.name),
        h(
          "div",
          { class: "meta" },
          head ? h("code", null, (record.heads.main ? "main " : "") + short(head)) : null,
          record.lands > 0 ? h("span", null, record.lands + " lands") : null,
          record.updated > 0 ? timeEl(record.updated) : null,
        ),
        record.last ? h("div", { class: "last" }, avatar(record.last.author), h("span", { class: "msg" }, firstLine(record.last.message))) : null,
      ),
    );
  };
  const draw = () => {
    const sorted = [...repos.values()].sort((left, right) => right.updated - left.updated || left.name.localeCompare(right.name));
    clear(cards, sorted.map(cardOf));
    count.textContent = String(sorted.length);
    empty.hidden = sorted.length > 0;
  };
  const merge = (records: (RepoRecord | undefined)[] | undefined) => {
    for (const record of records ?? []) if (record) repos.set(record.name, { ...repos.get(record.name), ...record });
  };
  clear(view, h("div", { class: "home" }, h("section", { class: "panel" }, h("h2", null, "Repositories", count), empty, cards), feed.section));
  const listener = (message: LiveMessage) => {
    if (message.type === "hello") {
      merge(message.repos);
      clear(feed.list);
      for (const land of [...message.feed].reverse().slice(0, FEED_ROWS_MAX)) feed.list.append(landRow(land, true));
      for (const row of feed.list.querySelectorAll(".fresh")) row.classList.remove("fresh");
    } else {
      merge(message.repos);
      for (const item of message.items) rate.add(prependItem(feed.list, item, true));
    }
    draw();
    for (const item of message.type === "lands" ? message.items : []) cards.querySelector('[data-repo="' + item.repo + '"] .card')?.classList.add("flash");
  };
  page.cleanup.push(globalLive.on(listener));
  if (globalLive.hello) listener(globalLive.hello);
  const listed = await api.repos();
  if (page.signal.aborted) return;
  for (const record of listed.repos) if (!repos.has(record.name)) repos.set(record.name, record);
  draw();
}

function refBar(repo: string, resolved: Resolved, kind: string, onPick?: (rev: string) => string): HTMLElement {
  const select = h("select", { class: "ref-select", "aria-label": "ref" });
  void refsOf(repo).then((refs) => {
    const names = refs.map((ref) => ref.name);
    if (resolved.ref === null) select.append(h("option", { value: resolved.id, selected: true }, short(resolved.id)));
    for (const name of names) select.append(h("option", { value: name, selected: name === resolved.ref }, name));
  });
  select.addEventListener("change", () => navigate(onPick ? onPick(select.value) : revUrl(repo, kind, select.value, resolved.path)));
  const following = resolved.ref !== null ? h("span", { class: "following", title: "updates live as " + resolved.ref + " moves" }, h("span", { class: "live-dot" }), "live") : h("span", { class: "pinned" }, "pinned");
  return h("div", { class: "refbar" }, select, following);
}

function breadcrumb(repo: string, resolved: Resolved, kindForLast: string): HTMLElement {
  const parts = resolved.path ? resolved.path.split("/") : [];
  const out: (Node | string)[] = [link(revUrl(repo, "tree", resolved.rev, ""), repo)];
  parts.forEach((part, index) => {
    out.push(h("span", { class: "sep" }, "/"));
    const sub = parts.slice(0, index + 1).join("/");
    out.push(index === parts.length - 1 ? h("strong", null, part) : link(revUrl(repo, index === parts.length - 1 ? kindForLast : "tree", resolved.rev, sub), part));
  });
  return h("nav", { class: "breadcrumb" }, out);
}

function headCard(repo: string, summary: Pick<Summary, "id" | "author" | "message" | "time">, ref: string | null): HTMLElement {
  const land = landsById.get(summary.id);
  return h(
    "div",
    { class: "headcard" },
    avatar(summary.author),
    h("div", { class: "body" }, h("div", { class: "line1" }, h("span", { class: "author" }, summary.author), link(changesetUrl(repo, summary.id), firstLine(summary.message))), h("div", { class: "line2" }, h("code", null, short(summary.id)), land?.rebased ? h("span", { class: "badge rebased" }, "rebased") : null, timeEl(summary.time))),
    ref ? link("/" + repo + "/commits/" + encodePath(ref), "History") : null,
  );
}

async function readme(repo: string, resolved: Resolved, dir: string, entries: { name: string; kind: string; hash: string; bytes: number }[]): Promise<HTMLElement | null> {
  const found = entries.find((entry) => entry.kind !== "dir" && README.test(entry.name));
  if (!found || found.bytes > BLOB_RENDER_BYTES_MAX) return null;
  const source = text(await api.blob(repo, found.hash));
  const body = h("div", { class: "markdown" });
  const path = (dir ? dir + "/" : "") + found.name;
  if (MARKDOWN.test(found.name)) {
    const { renderMarkdown } = await loadMarkdown();
    body.append(renderMarkdown(source, (relative, image) => resolveRelative(repo, resolved, dir, relative, image)));
  } else {
    body.append(h("pre", null, source));
  }
  return h("section", { class: "panel readme" }, h("div", { class: "panel-head" }, link(revUrl(repo, "blob", resolved.rev, path), found.name)), body);
}

function resolveRelative(repo: string, resolved: Resolved, dir: string, relative: string, image: boolean): string | null {
  const [pathPart, hash] = relative.split("#");
  const stack = dir ? dir.split("/") : [];
  for (const part of pathPart.split("/")) {
    if (part === "" || part === ".") continue;
    if (part === "..") stack.pop();
    else stack.push(decodeURIComponent(part));
  }
  const path = stack.join("/");
  if (image) return "/api/r/" + repo + "/raw/" + resolved.id + "/" + encodePath(path);
  return revUrl(repo, "blob", resolved.rev, path) + (hash ? "#" + hash : "");
}

function listing(repo: string, resolved: Resolved, dir: string, entries: { name: string; kind: string; hash: string; bytes: number }[]): HTMLElement {
  const sorted = [...entries].sort((left, right) => Number(right.kind === "dir") - Number(left.kind === "dir") || left.name.localeCompare(right.name));
  const rows = sorted.map((entry) => {
    const path = (dir ? dir + "/" : "") + entry.name;
    const isDir = entry.kind === "dir";
    return h("li", null, h("a", { href: revUrl(repo, isDir ? "tree" : "blob", resolved.rev, path) }, h("span", { class: isDir ? "icon dir" : "icon file", "aria-hidden": "true" }), h("span", { class: "name" }, entry.name), isDir ? null : h("span", { class: "size" }, bytes(entry.bytes))));
  });
  if (dir) rows.unshift(h("li", null, h("a", { href: revUrl(repo, "tree", resolved.rev, dir.split("/").slice(0, -1).join("/")) }, h("span", { class: "icon up", "aria-hidden": "true" }), h("span", { class: "name" }, ".."))));
  return h("ul", { class: "listing" }, rows);
}

async function treePage(page: Page, repo: string, rest: string[]): Promise<void> {
  const resolved = await resolve(repo, rest);
  setTabs(repo, "code", resolved?.ref ?? "main");
  setCrumbs(repo);
  if (resolved === null) {
    clear(view, h("div", { class: "empty panel" }, h("h2", null, repo + " is empty"), h("pre", null, "nv write --server " + location.origin + "/" + repo + " --ref main -m seed < edits")));
    return;
  }
  const changeset = await api.changeset(repo, resolved.id);
  const located = await api.entry(repo, resolved.id, resolved.path);
  if (page.signal.aborted) return;
  if (located.kind !== "dir") {
    navigate(revUrl(repo, "blob", resolved.rev, resolved.path), true);
    return;
  }
  const treePane = h("aside", { class: "tree-pane" });
  const toggle = h("button", { class: "tree-toggle", type: "button", "aria-expanded": "false" }, "Files");
  toggle.addEventListener("click", () => {
    const open = treePane.classList.toggle("open");
    toggle.setAttribute("aria-expanded", String(open));
  });
  const head = h("div", null, headCard(repo, changeset, resolved.ref));
  const list = h("div", { class: "panel listing-panel" }, listing(repo, resolved, resolved.path, located.entries));
  const readmeSlot = h("div");
  clear(view, h("div", { class: "toolbar" }, refBar(repo, resolved, "tree"), toggle), resolved.path ? breadcrumb(repo, resolved, "tree") : null, h("div", { class: "split" }, treePane, h("div", { class: "main-col" }, head, list, readmeSlot)));
  void readme(repo, resolved, resolved.path, located.entries).then((section) => section && !page.signal.aborted && readmeSlot.replaceChildren(section));
  let tree: TreeHandle | null = null;
  let root = changeset.root;
  const loadPaths = async (rootHash: string) => (await api.paths(repo, rootHash)).paths;
  void Promise.all([loadTree(), loadPaths(root)]).then(([module, paths]) => {
    if (page.signal.aborted) return;
    tree = module.mountTree(treePane, {
      paths,
      selected: resolved.path ? resolved.path + "/" : undefined,
      onOpen: (path) => navigate(revUrl(repo, "blob", resolved.rev, path)),
      onExpand: (dir) => void expand(dir),
    });
    page.cleanup.push(() => tree?.destroy());
  });
  const expand = async (dir: string) => {
    const entry = await api.entry(repo, resolved.id, dir.replace(/\/$/, ""));
    if (entry.kind === "dir") tree?.add(entry.entries.map((item) => dir + item.name + (item.kind === "dir" ? "/" : "")));
  };
  let statusTimer: ReturnType<typeof setTimeout> | null = null;
  follow(page, repo, resolved, async (id, item) => {
    const next = await api.changeset(repo, id);
    if (page.signal.aborted || resolved.id !== id) return;
    head.replaceChildren(headCard(repo, next, resolved.ref));
    head.firstElementChild?.classList.add("flash");
    if (next.root === root) return;
    root = next.root;
    const [paths, here] = await Promise.all([loadPaths(next.root), api.entry(repo, id, resolved.path).catch(() => null)]);
    if (page.signal.aborted || resolved.id !== id) return;
    tree?.reset(paths);
    if (here && here.kind === "dir") {
      list.replaceChildren(listing(repo, resolved, resolved.path, here.entries));
      void readme(repo, resolved, resolved.path, here.entries).then((section) => section && !page.signal.aborted && readmeSlot.replaceChildren(section));
    }
    const touched = item.lands.flatMap((land) => land.paths.filter((entry) => entry.op === "put").map((entry) => ({ path: entry.path, status: "modified" as const })));
    tree?.status(touched);
    for (const entry of touched) list.querySelector('a[href$="/' + CSS.escape(encodePath(entry.path)) + '"]')?.classList.add("flash");
    if (statusTimer) clearTimeout(statusTimer);
    statusTimer = setTimeout(() => tree?.status([]), STATUS_HOLD_MS);
  });
  page.cleanup.push(() => statusTimer && clearTimeout(statusTimer));
}

function fileHeader(repo: string, resolved: Resolved, size: number, hash: string, active: string): HTMLElement {
  const actions: [string, string, string][] = [
    ["blob", "Code", revUrl(repo, "blob", resolved.rev, resolved.path)],
    ["blame", "Blame", revUrl(repo, "blame", resolved.rev, resolved.path)],
    ["history", "History", revUrl(repo, "history", resolved.rev, resolved.path)],
  ];
  return h(
    "div",
    { class: "filehead" },
    h("div", { class: "fileinfo" }, h("span", null, bytes(size)), h("code", { title: "blob " + hash }, short(hash))),
    h("div", { class: "seg" }, actions.map(([key, label, href]) => h("a", { href, class: key === active ? "active" : null }, label)), h("a", { href: api.blobUrl(repo, hash), target: "_blank", rel: "noopener" }, "Raw")),
  );
}

async function lastChange(repo: string, resolved: Resolved, slot: HTMLElement, signal: AbortSignal): Promise<void> {
  try {
    const answer = await api.history(repo, resolved.id, resolved.path);
    const latest = answer.entries[0];
    if (latest && !signal.aborted) slot.replaceChildren(headCard(repo, latest, null));
  } catch {}
}

async function blobPage(page: Page, repo: string, rest: string[]): Promise<void> {
  const resolved = await resolve(repo, rest);
  if (resolved === null) throw new Error(repo + " is empty");
  setTabs(repo, "code", resolved.ref ?? "main");
  setCrumbs(repo);
  const name = resolved.path.split("/").pop() ?? "";
  document.title = name + " · " + repo;
  const notice = h("div");
  const last = h("div");
  const holder = h("div");
  clear(view, h("div", { class: "toolbar" }, refBar(repo, resolved, "blob")), breadcrumb(repo, resolved, "blob"), notice, last, holder);
  let hash = "";
  let cleanupCode: (() => void) | null = null;
  page.cleanup.push(() => cleanupCode?.());
  const show = async (located: { hash: string; bytes: number; kind: string }) => {
    hash = located.hash;
    void lastChange(repo, resolved, last, page.signal);
    const body = h("div", { class: "panel code" });
    const head = fileHeader(repo, resolved, located.bytes, located.hash, "blob");
    if (located.bytes > BLOB_RENDER_BYTES_MAX) {
      body.append(h("div", { class: "empty" }, "This file is " + bytes(located.bytes) + ". ", h("a", { href: api.blobUrl(repo, located.hash) }, "View raw")));
      holder.replaceChildren(head, body);
      return;
    }
    if (IMAGE.test(name)) {
      body.append(h("div", { class: "image" }, h("img", { src: api.blobUrl(repo, located.hash), alt: name })));
      holder.replaceChildren(head, body);
      return;
    }
    const content = await api.blob(repo, located.hash);
    if (page.signal.aborted || hash !== located.hash) return;
    if (isBinary(content)) {
      body.append(h("div", { class: "empty" }, "Binary file, " + bytes(content.length) + ". ", h("a", { href: api.blobUrl(repo, located.hash) }, "Download")));
      holder.replaceChildren(head, body);
      return;
    }
    const source = text(content);
    cleanupCode?.();
    cleanupCode = null;
    if (MARKDOWN.test(name) && !location.hash.startsWith("#L")) {
      const { renderMarkdown } = await loadMarkdown();
      const dir = resolved.path.split("/").slice(0, -1).join("/");
      body.classList.add("markdown");
      body.append(renderMarkdown(source, (relative, image) => resolveRelative(repo, resolved, dir, relative, image)));
      holder.replaceChildren(head, body);
      return;
    }
    holder.replaceChildren(head, body);
    const { renderFile } = await loadCode();
    if (page.signal.aborted || hash !== located.hash) return;
    cleanupCode = renderFile(body, name, source);
  };
  const located = await api.entry(repo, resolved.id, resolved.path);
  if (located.kind === "dir") {
    navigate(revUrl(repo, "tree", resolved.rev, resolved.path), true);
    return;
  }
  await show(located);
  follow(page, repo, resolved, async (id, item) => {
    const next = await api.entry(repo, id, resolved.path).catch(() => null);
    if (page.signal.aborted || resolved.id !== id) return;
    if (next === null) {
      notice.replaceChildren(h("div", { class: "notice warn" }, "Deleted on " + resolved.ref + " just now."));
      return;
    }
    if (next.kind === "dir" || next.hash === hash) return;
    const by = item.lands.find((land) => land.paths.some((entry) => entry.path === resolved.path));
    notice.replaceChildren(h("div", { class: "notice flash" }, "Updated " + ago(Date.now()) + (by ? " by " + by.author + ": " + firstLine(by.message) : "")));
    await show(next);
  });
}

async function blamePage(page: Page, repo: string, rest: string[]): Promise<void> {
  const resolved = await resolve(repo, rest);
  if (resolved === null) throw new Error(repo + " is empty");
  setTabs(repo, "code", resolved.ref ?? "main");
  setCrumbs(repo);
  const holder = h("div");
  clear(view, h("div", { class: "toolbar" }, refBar(repo, resolved, "blame")), breadcrumb(repo, resolved, "blame"), holder);
  let shown = "";
  const draw = async () => {
    const located = await api.entry(repo, resolved.id, resolved.path);
    if (located.kind === "dir") throw new Error(resolved.path + " is a directory");
    if (located.hash === shown) return;
    const [blame, content] = await Promise.all([api.blame(repo, resolved.id, resolved.path), api.blob(repo, located.hash)]);
    if (page.signal.aborted) return;
    shown = located.hash;
    const lines = text(content).split("\n");
    if (lines[lines.length - 1] === "") lines.pop();
    const blocks = blame.ranges.map((range) => {
      const summary = blame.changesets[range.id];
      const code = h("pre", { class: "blame-code" });
      for (let line = range.start; line < Math.min(range.end, lines.length); line++) code.append(h("span", { class: "ln", id: "L" + (line + 1) }, String(line + 1)), lines[line] + "\n");
      return h(
        "div",
        { class: "blame-block" },
        h("div", { class: "blame-meta" }, summary ? [avatar(summary.author), h("div", null, link(changesetUrl(repo, range.id), firstLine(summary.message)), h("div", { class: "line2" }, h("span", null, summary.author), timeEl(summary.time)))] : link(changesetUrl(repo, range.id), short(range.id))),
        code,
      );
    });
    holder.replaceChildren(fileHeader(repo, resolved, located.bytes, located.hash, "blame"), h("div", { class: "panel blame" }, blocks));
  };
  await draw();
  follow(page, repo, resolved, () => void draw().catch((error) => holder.replaceChildren(errorBox(error))));
}

function summaryRow(repo: string, summary: Summary, extra: (Node | null)[] = []): HTMLElement {
  const land = landsById.get(summary.id);
  return h(
    "li",
    { class: "row", "data-id": summary.id },
    avatar(summary.author),
    h(
      "div",
      { class: "body" },
      h("div", { class: "line1" }, link(changesetUrl(repo, summary.id), firstLine(summary.message))),
      h("div", { class: "line2" }, h("span", { class: "author" }, summary.author), h("code", { class: "short" }, short(summary.id).slice(0, 7)), h("span", { class: "count" }, summary.files + (summary.files === 1 ? " file" : " files")), land ? h("span", { class: land.rebased ? "badge rebased" : "badge ff" }, land.rebased ? "rebased" : "fast-forward") : null, timeEl(summary.time), ...extra),
    ),
    h("a", { class: "sha", href: changesetUrl(repo, summary.id) }, short(summary.id)),
  );
}

async function historyPage(page: Page, repo: string, rest: string[]): Promise<void> {
  const resolved = await resolve(repo, rest);
  if (resolved === null) throw new Error(repo + " is empty");
  setTabs(repo, "code", resolved.ref ?? "main");
  setCrumbs(repo);
  const list = h("ol", { class: "rows" });
  clear(view, h("div", { class: "toolbar" }, refBar(repo, resolved, "history")), breadcrumb(repo, resolved, "history"), h("section", { class: "panel" }, h("h2", null, "History of ", h("code", null, resolved.path || "/")), list));
  const draw = async () => {
    const answer = await api.history(repo, resolved.id, resolved.path);
    if (page.signal.aborted) return;
    list.replaceChildren(...answer.entries.map((summary) => summaryRow(repo, summary, [link(revUrl(repo, "blob", summary.id, resolved.path), "view")])));
  };
  await draw();
  follow(page, repo, resolved, () => void draw());
}

async function commitsPage(page: Page, repo: string, rest: string[]): Promise<void> {
  const resolved = await resolve(repo, rest);
  setTabs(repo, "commits", resolved?.ref ?? "main");
  setCrumbs(repo);
  if (resolved === null) {
    clear(view, h("div", { class: "empty panel" }, repo + " has no changesets yet."));
    return;
  }
  const list = h("ol", { class: "rows" });
  const moreButton = h("button", { class: "more-button", type: "button" }, "Older changesets");
  const banner = h("div");
  clear(view, h("div", { class: "toolbar" }, refBar(repo, resolved, "commits", (rev) => "/" + repo + "/commits/" + encodePath(rev))), banner, h("section", { class: "panel" }, h("h2", null, "Changesets on ", h("code", null, resolved.ref ?? short(resolved.id))), list, moreButton));
  let next: string | null = null;
  let top = resolved.id;
  const page1 = await api.log(repo, resolved.id, LOG_PAGE);
  if (page.signal.aborted) return;
  list.replaceChildren(...page1.entries.map((summary) => summaryRow(repo, summary)));
  next = page1.next;
  moreButton.hidden = next === null;
  moreButton.addEventListener("click", async () => {
    if (next === null) return;
    moreButton.disabled = true;
    const older = await api.log(repo, next, LOG_PAGE);
    list.append(...older.entries.map((summary) => summaryRow(repo, summary)));
    next = older.next;
    moreButton.hidden = next === null;
    moreButton.disabled = false;
  });
  let pending = Promise.resolve();
  follow(page, repo, resolved, (id) => {
    pending = pending.then(async () => {
      const fresh = await api.log(repo, id, LOG_PAGE);
      if (page.signal.aborted) return;
      const known = fresh.entries.findIndex((summary) => summary.id === top);
      const added = known < 0 ? fresh.entries : fresh.entries.slice(0, known);
      top = id;
      const rows = added.map((summary) => summaryRow(repo, summary));
      for (const row of rows) row.classList.add("fresh");
      if (known < 0) rows.push(h("li", { class: "gap" }, "more changesets landed in between"));
      list.prepend(...rows);
      while (list.children.length > FEED_ROWS_MAX * 2) list.lastElementChild?.remove();
    });
  });
}

async function changesetPage(page: Page, repo: string, id: string): Promise<void> {
  if (!HEX.test(id)) throw new Error("want a 64-hex changeset id");
  setTabs(repo, "commits", "main");
  setCrumbs(repo, [h("span", { class: "sep" }, "/"), h("code", null, short(id))]);
  const [changeset, diff] = await Promise.all([api.changeset(repo, id), api.diff(repo, id)]);
  if (page.signal.aborted) return;
  const land = landsById.get(id);
  const lines = changeset.message.split("\n");
  const rest = lines.slice(1).join("\n").trim();
  let split = matchMedia("(min-width: 1100px)").matches;
  const added = diff.files.filter((file) => file.status === "added").length;
  const deleted = diff.files.filter((file) => file.status === "deleted").length;
  const styleButton = h("button", { type: "button", class: "seg-button" }, split ? "Unified" : "Split");
  const header = h(
    "section",
    { class: "panel cs-head" },
    h("h1", null, firstLine(changeset.message)),
    rest ? h("pre", { class: "cs-body" }, rest) : null,
    h("div", { class: "cs-meta" }, avatar(changeset.author), h("span", { class: "author" }, changeset.author), timeEl(changeset.time), land ? h("span", { class: land.rebased ? "badge rebased" : "badge ff" }, land.rebased ? "rebased by the server" : "fast-forward") : null),
    h(
      "dl",
      { class: "cs-ids" },
      h("dt", null, "changeset"),
      h("dd", null, h("code", { class: "copy", title: "click to copy" }, id)),
      ...changeset.parents.flatMap((parent, index) => [h("dt", null, index === 0 ? "parent" : "merged"), h("dd", null, link(changesetUrl(repo, parent), h("code", null, short(parent))))]),
      h("dt", null, "tree"),
      h("dd", null, link(revUrl(repo, "tree", id, ""), "browse files at this changeset")),
    ),
  );
  header.querySelector(".copy")?.addEventListener("click", () => void navigator.clipboard?.writeText(id));
  const summary = h(
    "div",
    { class: "cs-files-head" },
    h("span", null, diff.files.length + diff.truncated + (diff.files.length + diff.truncated === 1 ? " file changed" : " files changed")),
    added ? h("span", { class: "add" }, added + " added") : null,
    deleted ? h("span", { class: "del" }, deleted + " deleted") : null,
    styleButton,
  );
  const fileList = h(
    "ol",
    { class: "cs-files" },
    diff.files.map((file, index) => h("li", null, h("span", { class: "st st-" + file.status }, file.status[0].toUpperCase()), h("a", { href: "#f" + index }, file.path))),
  );
  const diffs = h("div", { class: "diffs" });
  clear(view, header, h("section", { class: "panel" }, summary, fileList), diffs, diff.truncated ? h("div", { class: "notice" }, diff.truncated + " more files not shown") : null);
  const cleanups = new Map<number, () => void>();
  page.cleanup.push(() => cleanups.forEach((cleanup) => cleanup()));
  const slots = diff.files.map((file, index) => h("div", { class: "diff-slot", id: "f" + index, "data-index": index }, h("div", { class: "diff-title" }, h("span", { class: "st st-" + file.status }, file.status), h("span", null, file.path))));
  diffs.append(...slots);
  const drawDiff = async (file: DiffFile, slot: HTMLElement, index: number) => {
    if (Math.max(file.oldBytes, file.newBytes) > DIFF_RENDER_BYTES_MAX) {
      slot.append(h("div", { class: "empty" }, "Large file, diff not rendered."));
      return;
    }
    const [before, after, module] = await Promise.all([file.oldBlob ? api.blob(repo, file.oldBlob) : null, file.newBlob && file.status !== "deleted" ? api.blob(repo, file.newBlob) : null, loadCode()]);
    if (page.signal.aborted) return;
    if ((before && isBinary(before)) || (after && isBinary(after))) {
      slot.append(h("div", { class: "empty" }, "Binary file."));
      return;
    }
    slot.querySelector(".diff-title")?.remove();
    const body = h("div", { class: "diff-body" });
    slot.append(body);
    cleanups.get(index)?.();
    cleanups.set(index, module.renderDiff(body, file.path, before ? text(before) : null, after ? text(after) : null, split));
  };
  const drawn = new Set<number>();
  const observer = new IntersectionObserver(
    (entries) => {
      for (const entry of entries) {
        if (!entry.isIntersecting) continue;
        const index = Number((entry.target as HTMLElement).dataset.index);
        if (drawn.has(index)) continue;
        drawn.add(index);
        observer.unobserve(entry.target);
        void drawDiff(diff.files[index], slots[index], index).catch((error) => slots[index].append(errorBox(error)));
      }
    },
    { rootMargin: "800px 0px" },
  );
  slots.forEach((slot) => observer.observe(slot));
  page.cleanup.push(() => observer.disconnect());
  styleButton.addEventListener("click", () => {
    split = !split;
    styleButton.textContent = split ? "Unified" : "Split";
    for (const index of drawn) {
      const slot = slots[index];
      slot.querySelector(".diff-body")?.remove();
      void drawDiff(diff.files[index], slot, index);
    }
  });
}

async function refsPage(page: Page, repo: string): Promise<void> {
  setTabs(repo, "refs", "main");
  setCrumbs(repo);
  const refs = await refsOf(repo, true);
  if (page.signal.aborted) return;
  const rows = new Map<string, HTMLElement>();
  const rowOf = (name: string, id: string) => {
    const row = h("li", { class: "row" }, h("div", { class: "body" }, h("div", { class: "line1" }, link("/" + repo + "/commits/" + encodePath(name), name)), h("div", { class: "line2 head" }, h("code", null, short(id)))), link(revUrl(repo, "tree", name, ""), "Browse"));
    void api.changeset(repo, id).then((summary) => row.querySelector(".head")?.replaceChildren(link(changesetUrl(repo, id), h("code", null, short(id))), h("span", null, firstLine(summary.message)), h("span", { class: "author" }, summary.author), timeEl(summary.time)));
    return row;
  };
  const list = h("ol", { class: "rows" }, refs.map((ref) => {
    const row = rowOf(ref.name, ref.id);
    rows.set(ref.name, row);
    return row;
  }));
  clear(view, h("section", { class: "panel" }, h("h2", null, "Refs ", h("span", { class: "count" }, String(refs.length))), refs.length ? list : h("div", { class: "empty" }, "No refs yet.")));
  onItems(page, repoSocket(repo), repo, (item) => {
    for (const [name, id] of Object.entries(item.heads)) {
      const row = rowOf(name, id);
      row.classList.add("flash");
      const old = rows.get(name);
      if (old) old.replaceWith(row);
      else list.prepend(row);
      rows.set(name, row);
    }
  });
}

async function activityPage(page: Page, repo: string): Promise<void> {
  setTabs(repo, "activity", "main");
  setCrumbs(repo);
  const live = repoSocket(repo);
  const rate = new Rate();
  const feed = feedSection(page, "Lands on " + repo, rate);
  clear(view, feed.section);
  const fill = (message: LiveMessage | null) => {
    if (!message || message.type !== "hello") return;
    clear(feed.list);
    for (const land of [...message.feed].reverse()) feed.list.append(landRow(land, false));
    for (const row of feed.list.querySelectorAll(".fresh")) row.classList.remove("fresh");
    if (message.feed.length === 0) feed.list.append(h("li", { class: "empty" }, "Waiting for the next land…"));
  };
  fill(live.hello);
  page.cleanup.push(live.on((message) => message.type === "hello" && fill(message)));
  onItems(page, live, repo, (item) => {
    feed.list.querySelector(".empty")?.remove();
    rate.add(prependItem(feed.list, item, false));
  });
}

void render();
