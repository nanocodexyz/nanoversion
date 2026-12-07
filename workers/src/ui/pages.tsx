import { type ReactNode, Suspense, createContext, use, useContext } from "react";
import { renderToReadableStream } from "react-dom/server";
import { styles as siteStyles } from "nds/site";
import { Badge, Bar, type Crumb, Empty, Frame, Land, type LandItem, Main, More, Nav, Repo as RepoCard, type RepoItem, Repos, Row, Rows, Section, Sparkline, Stat, Stats, Stream, Time, Toolbar, ago, plural, rate } from "nds/swarm";
import { ASSET_VER, CLIENT_SCRIPT, DIFFS_CSS_HREF } from "./assets";
import { CSS_SLOT, RawHtml, styled } from "./css";
import { ApiError, type BlameResult, type DiffFile, type DiffResult, HEX, HUB_CACHE_TTL_MS, HUB_STALE_MS, type Inner, type Located, type LogResult, REPO_NAME, Repo, type Summary, type UiEnv, blameData, diffData, entryData, historyData, hubSnapshot, logData, lookupRepoPresence, parallel, pathTarget } from "./api";
import { type EdgeHandle, type RenderedDiff, blameLinesHtml, changedLineSpan, escapeHtml, isBinaryBytes, plainFileHtml, recallBlameLines, recallDiffHtml, recallFileHtml, renderDiffHtml, renderFileHtml, withinHighlightBounds } from "./highlight";
import { type HubSnapshot, type RepoRecord } from "./hub";
import { LANES_MAX } from "../lanes";
import { LIVE_PATH, type LandEvent, type Snapshot } from "./live";

const FRAGMENT_HEADER = "x-nds-fragment";
const TITLE_HEADER = "x-nds-title";
const CACHED_AT_HEADER = "x-nv-cached-at";
const CACHE_STATUS_HEADER = "x-nv-cache";
const IMMUTABLE = "public, max-age=31536000, immutable";
const FRESH = "no-store";
const SSR_FRESH_SECONDS = 2;
const SSR_STALE_SECONDS = 86400;
const SSR_CACHE_SECONDS = SSR_FRESH_SECONDS + SSR_STALE_SECONDS;
const SSR_CACHE_CONTROL = "public, max-age=" + SSR_FRESH_SECONDS + ", stale-while-revalidate=" + SSR_STALE_SECONDS;
const SSR_STORE_CACHE_CONTROL = "public, max-age=" + SSR_CACHE_SECONDS;
const SSR_REFRESHING_MAX = 256;
const PAGE_MEMORY_BYTES_MAX = 4 * 1024 * 1024;
const PAGE_MEMORY_ENTRY_MAX = 256 * 1024;
const PAGE_MEMORY_OVERHEAD = 256;
const DEFAULT_VARY = FRAGMENT_HEADER;
const DEVICE_VARY = FRAGMENT_HEADER + ", sec-ch-ua-mobile, user-agent";
const HUB_REPOS_SSR_MAX = 12;
const HUB_FEED_SSR_MAX = 10;
const REPO_FEED_SSR_MAX = 16;
const HEAT_FLOOR = 0.08;
const LANES_KEY = "/_nv_lanes";
const SHELL_END = 'src="' + CLIENT_SCRIPT + '"';
const LINK_HEADER = "<" + CLIENT_SCRIPT + ">; rel=modulepreload";
const CODE_HEADERS = { link: LINK_HEADER + ", <" + DIFFS_CSS_HREF + ">; rel=preload; as=style" };
const MOBILE_UA = /Mobile|Android|iPhone|iPod|Mobi/i;
const IMAGE_EXT = /\.(png|jpe?g|gif|webp|avif|ico|svg)$/i;
const README_NAME = /^readme(\.(md|markdown|txt|rst))?$/i;
const BLOB_RENDER_BYTES_MAX = 512 * 1024;
const DIFF_FILE_BYTES_MAX = 512 * 1024;
const DIFF_FILES_HIGHLIGHT_MAX = 40;
const DIFF_FILE_LINES_MAX = 1500;
const DIFF_PAGE_LINES_MAX = 2500;
const BLOB_FETCH_PARALLEL = 12;
const LOG_PAGE = 40;
const TREE_PAGE = 500;
const REFS_PAGE = 200;
const NAME_ORDER = new Intl.Collator();
const HISTORY_PAGE = 60;
const utf8 = new TextDecoder("utf-8", { fatal: false, ignoreBOM: true });
const refreshing = new Set<string>();

interface HeldPage {
  bytes: Uint8Array;
  status: number;
  headers: [string, string][];
  atMs: number;
}

const PAGE_HEADERS = ["content-type", "link", FRAGMENT_HEADER, TITLE_HEADER];
const heldPages = new Map<string, HeldPage>();
let heldPageBytes = 0;
const RawContext = createContext<RawHtml | null>(null);

function useRaw(): (html: string) => string {
  const raws = useContext(RawContext);
  return raws === null ? (html) => html : (html) => raws.add(html);
}

interface NavSpec {
  current: string;
  items: Crumb[];
}

interface PageMeta {
  title: string;
  crumbs: Crumb[];
  nav: NavSpec | null;
  livePath: string;
  mode: "hub" | "repo" | "static";
  series?: string;
}

interface ResolvedRef {
  ref: string | null;
  id: string;
  path: string;
  rev: string;
}

interface RenderedDiffFile {
  file: DiffFile;
  html: string | null;
  note: string | null;
  lines: number;
}

interface RenderedBlob {
  kind: "image" | "binary" | "large" | "code";
  html?: string;
  lines?: number;
  rawUrl: string;
  bytes: number;
}

function firstLine(message: string): string {
  const nl = message.indexOf("\n");
  return (nl < 0 ? message : message.slice(0, nl)).trim() || "(no message)";
}

function formatBytes(size: number): string {
  if (size < 1024) return size + " B";
  if (size < 1024 * 1024) return (size / 1024).toFixed(1) + " KB";
  return (size / (1024 * 1024)).toFixed(2) + " MB";
}

function shortId(id: string): string {
  return id.slice(0, 8);
}

function toLandItem(land: LandEvent, showRepo: boolean): LandItem {
  return {
    author: land.author,
    files: land.files,
    href: "/" + land.repo + "/changeset/" + land.id,
    message: firstLine(land.message),
    paths: land.paths.map((entry) => ({ deleted: entry.op === "delete", path: entry.path })),
    rebased: land.rebased,
    refName: land.ref,
    repo: showRepo ? { href: "/" + land.repo, name: land.repo } : undefined,
    rounds: land.attempts,
    time: land.time,
  };
}

function activeRates(values: readonly number[] | undefined): readonly number[] {
  if (!values || values.length === 0) return [];
  for (let i = 0; i < values.length; i++) if (values[i] !== 0) return values;
  return [];
}

function toRepoItem(record: RepoRecord): RepoItem {
  return {
    href: "/" + record.name,
    lands: record.lands,
    last: record.last ? { author: record.last.author, message: firstLine(record.last.message) } : null,
    name: record.name,
    rates: activeRates(record.rates),
    updated: record.updated,
  };
}

function repoNav(repo: string, current: string, refName: string): NavSpec {
  const encRef = pathTarget(refName);
  return {
    current,
    items: [
      { href: "/" + repo, label: "Live" },
      { href: "/" + repo + "/tree/" + encRef, label: "Code" },
      { href: "/" + repo + "/commits/" + encRef, label: "Commits" },
      { href: "/" + repo + "/refs", label: "Refs" },
    ],
  };
}

function sortRefs(refs: { name: string; id: string }[]): { name: string; id: string }[] {
  return [...refs].sort((left, right) => {
    const rank = (name: string) => (name === "main" ? 0 : name === "master" ? 1 : 2);
    const diff = rank(left.name) - rank(right.name);
    return diff !== 0 ? diff : left.name.localeCompare(right.name);
  });
}

function headsToRefs(heads: Record<string, string>): { name: string; id: string }[] {
  const out: { name: string; id: string }[] = [];
  for (const [name, id] of Object.entries(heads)) {
    if (!name.startsWith("nv/")) out.push({ name, id });
  }
  return sortRefs(out);
}

function pickDefaultRef(refs: { name: string; id: string }[]): { name: string; id: string } | null {
  return refs.find((r) => r.name === "main") ?? refs.find((r) => r.name === "master") ?? refs[0] ?? null;
}

function pickDefaultRefName(heads: Record<string, string> | undefined): string {
  if (!heads) return "main";
  const found = pickDefaultRef(headsToRefs(heads));
  return found ? found.name : "main";
}

async function resolveRef(env: UiEnv, repo: Repo, rest: string[]): Promise<ResolvedRef> {
  if (rest.length > 0 && HEX.test(rest[0])) {
    return { ref: null, id: rest[0], path: rest.slice(1).join("/"), rev: rest[0] };
  }
  const [presence, direct] = await Promise.all([
    lookupRepoPresence(env, repo.name),
    rest.length > 0 ? repo.ref(rest[0]).catch(() => null) : Promise.resolve(null),
  ]);
  if (direct !== null) return { ref: rest[0], id: direct, path: rest.slice(1).join("/"), rev: rest[0] };
  if (!presence.exists) {
    throw new ApiError(404, rest.length === 0 ? "repository has no refs" : "no ref or changeset named " + rest[0]);
  }
  if (rest.length === 0) {
    const preferred = pickDefaultRefName(presence.hub?.heads);
    const preferredId = await repo.ref(preferred).catch(() => null);
    if (preferredId !== null) return { ref: preferred, id: preferredId, path: "", rev: preferred };
    if (preferred !== "main") {
      const mainId = await repo.ref("main").catch(() => null);
      if (mainId !== null) return { ref: "main", id: mainId, path: "", rev: "main" };
    }
    const refs = await repo.refs();
    const def = pickDefaultRef(refs);
    if (!def) throw new ApiError(404, "repository has no refs");
    return { ref: def.name, id: def.id, path: "", rev: def.name };
  }
  if (rest.length > 1 && presence.hub !== null) {
    const hubNames = Object.keys(presence.hub.heads)
      .filter((name) => !name.startsWith("nv/"))
      .sort((a, b) => b.length - a.length || a.localeCompare(b));
    for (const candidate of hubNames) {
      const segs = candidate.split("/");
      if (segs.length <= rest.length && segs.every((seg, i) => rest[i] === seg)) {
        const id = await repo.ref(candidate).catch(() => null);
        if (id !== null) return { ref: candidate, id, path: rest.slice(segs.length).join("/"), rev: candidate };
      }
    }
  }
  const refs = await repo.refs();
  const sorted = [...refs].sort((a, b) => b.name.length - a.name.length || a.name.localeCompare(b.name));
  for (const candidate of sorted) {
    const segs = candidate.name.split("/");
    if (segs.length <= rest.length && segs.every((seg, i) => rest[i] === seg)) {
      return { ref: candidate.name, id: candidate.id, path: rest.slice(segs.length).join("/"), rev: candidate.name };
    }
  }
  throw new ApiError(404, "no ref or changeset named " + rest[0]);
}

function avgRate(values: readonly number[], windowSec = 5): number {
  if (values.length === 0) return 0;
  const slice = values.slice(-windowSec);
  return slice.reduce((a, b) => a + b, 0) / slice.length;
}

function combineRates(repos: RepoRecord[]): number[] {
  let maxLen = 0;
  for (const r of repos) if ((r.rates?.length ?? 0) > maxLen) maxLen = r.rates!.length;
  if (maxLen === 0) return [];
  const out = new Array<number>(maxLen).fill(0);
  for (const r of repos) {
    const rates = r.rates ?? [];
    const offset = maxLen - rates.length;
    for (let i = 0; i < rates.length; i++) out[offset + i] += rates[i];
  }
  return out;
}

function isMobileDevice(request: Request): boolean {
  const chMobile = request.headers.get("sec-ch-ua-mobile");
  if (chMobile === "?1") return true;
  if (chMobile === "?0") return false;
  return MOBILE_UA.test(request.headers.get("user-agent") ?? "");
}

function detectDiffView(request: Request, url: URL): { view: "unified" | "split"; explicit: boolean } {
  const param = url.searchParams.get("view");
  if (param === "unified" || param === "split") return { view: param, explicit: true };
  return { view: isMobileDevice(request) ? "unified" : "split", explicit: false };
}

function ssrCacheKey(url: URL, isFragment: boolean, device: string): Request {
  const key = new URL(url.origin + "/__ssr" + url.pathname);
  const params = new URLSearchParams(url.search);
  params.set("__frag", isFragment ? "1" : "0");
  if (device !== "") params.set("__dev", device);
  params.set("__v", ASSET_VER);
  key.search = params.toString();
  return new Request(key.toString(), { method: "GET" });
}

function buildStoredResponse(response: Response, body: BodyInit | null, storeCacheControl: string, cachedAtMs: number): Response {
  const headers = new Headers(response.headers);
  headers.delete("vary");
  headers.delete("set-cookie");
  headers.delete(CACHE_STATUS_HEADER);
  headers.set("cache-control", storeCacheControl);
  if (cachedAtMs > 0) headers.set(CACHED_AT_HEADER, String(cachedAtMs));
  return new Response(body, { status: response.status, headers });
}

function buildClientHitResponse(hit: Response, isHead: boolean, cacheControl: string, vary: string, statusTag: string): Response {
  const headers = new Headers(hit.headers);
  headers.delete(CACHED_AT_HEADER);
  headers.set("cache-control", cacheControl);
  headers.set("vary", vary);
  headers.set(CACHE_STATUS_HEADER, statusTag);
  if (isHead) {
    void hit.body?.cancel();
    return new Response(null, { status: hit.status, headers });
  }
  return new Response(hit.body, { status: hit.status, headers });
}

// Rendered pages that are not immutable also live in the isolate, so a warm isolate answers a repeat GET without
// the Cache API round trip. They follow the same fresh and stale-while-revalidate windows as the edge copy.
function recallPage(key: string): HeldPage | undefined {
  const page = heldPages.get(key);
  if (page === undefined) return undefined;
  heldPages.delete(key);
  heldPages.set(key, page);
  return page;
}

function forgetPage(key: string): void {
  const page = heldPages.get(key);
  if (page === undefined) return;
  heldPages.delete(key);
  heldPageBytes -= page.bytes.length + key.length * 2 + PAGE_MEMORY_OVERHEAD;
}

function holdPage(key: string, bytes: Uint8Array, status: number, source: Headers, atMs: number): HeldPage {
  const headers: [string, string][] = [];
  for (const name of PAGE_HEADERS) {
    const value = source.get(name);
    if (value !== null) headers.push([name, value]);
  }
  const page: HeldPage = { bytes, status, headers, atMs };
  forgetPage(key);
  if (bytes.length > PAGE_MEMORY_ENTRY_MAX) return page;
  heldPages.set(key, page);
  heldPageBytes += bytes.length + key.length * 2 + PAGE_MEMORY_OVERHEAD;
  while (heldPageBytes > PAGE_MEMORY_BYTES_MAX) {
    const oldest = heldPages.keys().next().value as string;
    forgetPage(oldest);
  }
  return page;
}

function heldPageResponse(page: HeldPage, isHead: boolean, cacheControl: string, vary: string, statusTag: string): Response {
  const headers = new Headers(page.headers);
  headers.set("cache-control", cacheControl);
  headers.set("vary", vary);
  headers.set(CACHE_STATUS_HEADER, statusTag);
  return new Response(isHead ? null : page.bytes, { status: page.status, headers });
}

async function storeRendered(edge: Cache, cacheKey: Request, response: Response, body: ReadableStream<Uint8Array>, storeCacheControl: string, atMs: number): Promise<void> {
  const bytes = new Uint8Array(await new Response(body).arrayBuffer());
  holdPage(cacheKey.url, bytes, response.status, response.headers, atMs);
  await edge.put(cacheKey, buildStoredResponse(response, bytes, storeCacheControl, atMs));
}

function refreshPage(edge: Cache, cacheKey: Request, context: ExecutionContext, storeCacheControl: string, render: () => Promise<Response>): void {
  if (refreshing.has(cacheKey.url) || refreshing.size >= SSR_REFRESHING_MAX) return;
  refreshing.add(cacheKey.url);
  context.waitUntil(
    new Promise<void>((resolve) => setTimeout(resolve, 0))
      .then(() => render())
      .then((fresh) => {
        if (fresh.status !== 200 || fresh.body === null) return fresh.body?.cancel();
        return storeRendered(edge, cacheKey, fresh, fresh.body, storeCacheControl, Date.now());
      })
      .catch(() => undefined)
      .finally(() => {
        refreshing.delete(cacheKey.url);
      }),
  );
}

async function serveCachedSsr(
  request: Request,
  context: ExecutionContext,
  url: URL,
  isFragment: boolean,
  immutable: boolean,
  vary: string,
  render: () => Promise<Response>,
): Promise<Response> {
  const canCache = !request.headers.has("authorization");
  const isHead = request.method === "HEAD";
  if (!canCache) {
    const response = await render();
    if (isHead) {
      void response.body?.cancel();
      return new Response(null, { status: response.status, headers: response.headers });
    }
    return response;
  }
  const edge = caches.default;
  const cacheKey = ssrCacheKey(url, isFragment, vary === DEVICE_VARY ? (isMobileDevice(request) ? "m" : "d") : "");
  const clientCacheControl = immutable ? IMMUTABLE : SSR_CACHE_CONTROL;
  const storeCacheControl = immutable ? IMMUTABLE : SSR_STORE_CACHE_CONTROL;
  if (!immutable) {
    const held = recallPage(cacheKey.url);
    if (held !== undefined) {
      const ageMs = Date.now() - held.atMs;
      if (ageMs <= SSR_FRESH_SECONDS * 1000) return heldPageResponse(held, isHead, clientCacheControl, vary, "isolate");
      if (ageMs <= SSR_CACHE_SECONDS * 1000) {
        refreshPage(edge, cacheKey, context, storeCacheControl, render);
        return heldPageResponse(held, isHead, clientCacheControl, vary, "stale");
      }
      forgetPage(cacheKey.url);
    }
  }
  const hit = await edge.match(cacheKey);
  if (hit) {
    if (immutable) return buildClientHitResponse(hit, isHead, clientCacheControl, vary, "edge");
    const cachedAtMs = Number(hit.headers.get(CACHED_AT_HEADER) ?? "0");
    const ageMs = Date.now() - cachedAtMs;
    if (cachedAtMs > 0 && ageMs <= SSR_CACHE_SECONDS * 1000) {
      const page = holdPage(cacheKey.url, new Uint8Array(await hit.arrayBuffer()), hit.status, hit.headers, cachedAtMs);
      if (ageMs <= SSR_FRESH_SECONDS * 1000) return heldPageResponse(page, isHead, clientCacheControl, vary, "edge");
      refreshPage(edge, cacheKey, context, storeCacheControl, render);
      return heldPageResponse(page, isHead, clientCacheControl, vary, "stale");
    }
    void hit.body?.cancel();
  }
  const response = await render();
  const headers = new Headers(response.headers);
  headers.set("cache-control", response.status === 200 ? clientCacheControl : FRESH);
  headers.set("vary", vary);
  headers.set(CACHE_STATUS_HEADER, "miss");
  if (response.status !== 200 || response.body === null) {
    if (isHead) {
      void response.body?.cancel();
      return new Response(null, { status: response.status, headers });
    }
    return new Response(response.body, { status: response.status, headers });
  }
  const storedAtMs = immutable ? 0 : Date.now();
  if (isHead) {
    context.waitUntil(storeMiss(edge, cacheKey, response, response.body, storeCacheControl, storedAtMs, immutable).catch(() => undefined));
    return new Response(null, { status: response.status, headers });
  }
  const [clientBody, cacheBody] = response.body.tee();
  context.waitUntil(storeMiss(edge, cacheKey, response, cacheBody, storeCacheControl, storedAtMs, immutable).catch(() => undefined));
  return new Response(clientBody, { status: response.status, headers });
}

function storeMiss(edge: Cache, cacheKey: Request, response: Response, body: ReadableStream<Uint8Array>, storeCacheControl: string, atMs: number, immutable: boolean): Promise<void> {
  if (immutable) return edge.put(cacheKey, buildStoredResponse(response, body, storeCacheControl, atMs));
  return storeRendered(edge, cacheKey, response, body, storeCacheControl, atMs);
}

function Chrome(props: { meta: PageMeta; children: ReactNode }) {
  const { meta, children } = props;
  return (
    <>
      <Bar home={{ href: "/", label: "nanoversion" }} crumbs={meta.crumbs} />
      {meta.nav && <Nav current={meta.nav.current} items={meta.nav.items} label="repository" />}
      <Main>
        <div data-page="" data-mode={meta.mode} data-live-path={meta.livePath} data-series={meta.series} style={{ display: "contents" }}>
          {children}
        </div>
      </Main>
    </>
  );
}

function Document(props: { meta: PageMeta; children: ReactNode }) {
  const { meta, children } = props;
  return (
    <html lang="en" className="z-theme-nanocode-base z_scheme-light-dark">
      <head>
        <meta charSet="utf-8" />
        <meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover" />
        <meta name="color-scheme" content="light dark" />
        <meta name="description" content="nanoversion: version control for agent swarms, live." />
        <title>{meta.title}</title>
        <link
          rel="icon"
          href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 16 16'%3E%3Ccircle cx='8' cy='8' r='6' fill='%23ea4c0a'/%3E%3C/svg%3E"
        />
        <style dangerouslySetInnerHTML={{ __html: CSS_SLOT }} />
        <link rel="modulepreload" href={CLIENT_SCRIPT} />
      </head>
      <body className={siteStyles.body().className}>
        <div id="app">
          <Chrome meta={meta}>{children}</Chrome>
        </div>
        <script type="module" src={CLIENT_SCRIPT} />
      </body>
    </html>
  );
}

function LandTemplates(props: { showRepo: boolean; now: number }) {
  const sample: LandItem = {
    author: "",
    files: 1,
    href: "/",
    message: "",
    paths: [{ deleted: false, path: "" }],
    rebased: false,
    refName: "",
    repo: props.showRepo ? { href: "/", name: "" } : undefined,
    rounds: 1,
    time: props.now,
  };
  return (
    <>
      <template data-tpl="land">
        <Land land={sample} now={props.now} />
      </template>
      <template data-tpl="more">
        <More count={1} label="more lands" />
      </template>
    </>
  );
}

function RepoTemplate(props: { now: number }) {
  const sample: RepoItem = { href: "/", lands: 0, last: { author: "", message: "" }, name: "", rates: [0, 0], updated: props.now };
  return (
    <template data-tpl="repo">
      <RepoCard repo={sample} now={props.now} />
    </template>
  );
}

function HubView(props: { snapshot: HubSnapshot }) {
  const { snapshot } = props;
  const now = snapshot.now;
  const totalRepos = snapshot.repoCount;
  const visibleRepos = snapshot.repos.slice(0, HUB_REPOS_SSR_MAX);
  const totalLands = snapshot.landsTotal;
  const globalSeries = combineRates(snapshot.repos);
  const recent = snapshot.feed.slice(-HUB_FEED_SSR_MAX).reverse();
  const reposMeta = totalRepos > visibleRepos.length ? "top " + visibleRepos.length + " of " + plural(totalRepos, "repo") : plural(totalRepos, "repo");
  return (
    <>
      <Stats>
        <Stat label="Repositories" slot="repos" value={totalRepos.toLocaleString("en-US")} />
        <Stat label="Total lands" slot="lands" value={totalLands.toLocaleString("en-US")} />
        <Stat label="Lands / s" slot="rate" tone="agent" value={rate(avgRate(globalSeries))}>
          <Sparkline label="global lands per second" slot="spark" values={globalSeries} />
        </Stat>
        <Stat label="Stream" tone="accent" value="live" />
      </Stats>
      <Section title="Repositories" meta={reposMeta}>
        <Repos>
          {visibleRepos.length === 0 ? (
            <li data-empty="" style={{ listStyle: "none" }}>
              <Empty>No repositories yet. Push with nv write to start streaming.</Empty>
            </li>
          ) : (
            visibleRepos.map((record) => (
              <RepoCard key={record.name} repo={toRepoItem(record)} now={now} />
            ))
          )}
        </Repos>
      </Section>
      <Section title="Live lands" live meta={plural(recent.length, "recent")}>
        <Stream name="lands">
          {recent.length === 0 ? (
            <li data-empty="" style={{ listStyle: "none" }}>
              <Empty>Waiting for lands across the swarm.</Empty>
            </li>
          ) : (
            recent.map((land) => (
              <Land key={land.id} land={toLandItem(land, true)} now={now} />
            ))
          )}
        </Stream>
      </Section>
      <LandTemplates showRepo now={now} />
      <RepoTemplate now={now} />
    </>
  );
}

function heatOpacity(value: number, max: number): number {
  return Math.round((HEAT_FLOOR + (1 - HEAT_FLOOR) * Math.min(1, value / max)) * 100) / 100;
}

function LaneHeat(props: { heat: readonly number[]; lanes: number }) {
  const { heat, lanes } = props;
  const seed = Array.from({ length: lanes }, (_, lane) => Math.round((heat[lane] ?? 0) * 100) / 100);
  const max = Math.max(1, ...seed);
  let busiest = 0;
  for (let lane = 1; lane < lanes; lane++) if (seed[lane] > seed[busiest]) busiest = lane;
  return (
    <Section title="Lanes" meta={plural(lanes, "lane") + (seed[busiest] > 0 ? " · hottest #" + busiest : "")}>
      <div className="nv-heat" data-heat={JSON.stringify(seed)} aria-hidden="true">
        {seed.map((value, lane) => (
          <i key={lane} style={value > 0 ? { opacity: heatOpacity(value, max) } : undefined} />
        ))}
      </div>
    </Section>
  );
}

function RepoLiveView(props: { repo: string; snapshot: Snapshot; refs: { name: string; id: string }[]; lanes: number }) {
  const { repo, snapshot, refs, lanes } = props;
  const now = snapshot.now;
  const landsPerMin = snapshot.series.lands.reduce((a, b) => a + b, 0);
  const rebasedPerMin = snapshot.series.rebased.reduce((a, b) => a + b, 0);
  const conflictsPerMin = snapshot.series.conflicts.reduce((a, b) => a + b, 0);
  const rebasedPct = landsPerMin > 0 ? Math.round((rebasedPerMin / landsPerMin) * 100) + "%" : "0%";
  const recent = snapshot.feed.slice(-REPO_FEED_SSR_MAX).reverse();
  const heads = refs.length > 0 ? refs : headsToRefs(snapshot.heads);
  return (
    <>
      <Stats>
        <Stat label="Lands / s" slot="rate" tone="agent" value={rate(avgRate(snapshot.series.lands))}>
          <Sparkline label="lands per second" slot="spark" values={snapshot.series.lands} />
        </Stat>
        <Stat label="Active agents" slot="agents" tone="agent" value={snapshot.agents.toLocaleString("en-US")} />
        <Stat label="Rebased" slot="rebased" tone="accent" value={rebasedPct} />
        <Stat label="Conflicts (1m)" slot="conflicts" tone="middle" value={conflictsPerMin.toLocaleString("en-US")} />
      </Stats>
      {lanes > 1 && <LaneHeat heat={snapshot.lanes ?? []} lanes={lanes} />}
      {heads.length > 0 && (
        <Toolbar>
          {heads.slice(0, 12).map((ref) => (
            <a key={ref.name} className="nv-pill" href={"/" + repo + "/tree/" + pathTarget(ref.name)}>
              <span>{ref.name}</span>
              <span className="nv-muted nv-mono" data-ref-head={ref.name}>
                {shortId(ref.id)}
              </span>
            </a>
          ))}
          {heads.length > 12 && (
            <a className="nv-pill" href={"/" + repo + "/refs"}>
              +{heads.length - 12} refs
            </a>
          )}
        </Toolbar>
      )}
      <Section title="Live lands" live meta={plural(recent.length, "recent")}>
        <Stream name="lands">
          {recent.length === 0 ? (
            <li data-empty="" style={{ listStyle: "none" }}>
              <Empty>{"No lands recorded yet for " + repo + "."}</Empty>
            </li>
          ) : (
            recent.map((land) => (
              <Land key={land.id} land={toLandItem(land, false)} now={now} />
            ))
          )}
        </Stream>
      </Section>
      <LandTemplates showRepo={false} now={now} />
    </>
  );
}

function PathCrumbs(props: { repo: string; rev: string; path: string }) {
  const { repo, rev, path } = props;
  const encRev = pathTarget(rev);
  const segs = path ? path.split("/") : [];
  return (
    <Toolbar>
      <a className="nv-pill" href={"/" + repo + "/tree/" + encRev}>
        {rev}
      </a>
      {segs.map((seg, index) => {
        const sub = segs.slice(0, index + 1).join("/");
        const isLast = index === segs.length - 1;
        return (
          <span key={sub} style={{ display: "inline-flex", alignItems: "center", gap: "1ch" }}>
            <span className="nv-muted">/</span>
            {isLast ? (
              <strong>{seg}</strong>
            ) : (
              <a href={"/" + repo + "/tree/" + encRev + "/" + pathTarget(sub)}>{seg}</a>
            )}
          </span>
        );
      })}
    </Toolbar>
  );
}

function skipOf(url: URL): number {
  return Math.max(0, Math.trunc(Number(url.searchParams.get("skip"))) || 0);
}

function Pager(props: { href: string; skip: number; page: number; total: number }) {
  const { href, skip, page, total } = props;
  if (total <= page) return null;
  const to = Math.min(total, skip + page);
  return (
    <Toolbar>
      {skip > 0 && (
        <a className="nv-pill" href={skip - page > 0 ? href + "?skip=" + (skip - page) : href}>
          Previous
        </a>
      )}
      <span className="nv-muted">{(skip + 1).toLocaleString("en-US") + "–" + to.toLocaleString("en-US") + " of " + total.toLocaleString("en-US")}</span>
      {to < total && (
        <a className="nv-pill" href={href + "?skip=" + to}>
          Next
        </a>
      )}
    </Toolbar>
  );
}

function TreeView(props: {
  repo: string;
  resolved: ResolvedRef;
  dir: Extract<Located, { kind: "dir" }>;
  head: Summary;
  readme: { name: string; html: string; lines: number } | null;
  skip: number;
  now: number;
}) {
  const { repo, resolved, dir, head, readme, skip, now } = props;
  const raw = useRaw();
  const encRev = pathTarget(resolved.rev);
  const sorted = [...dir.entries].sort((a, b) => {
    if (a.kind === "dir" && b.kind !== "dir") return -1;
    if (a.kind !== "dir" && b.kind === "dir") return 1;
    return NAME_ORDER.compare(a.name, b.name);
  });
  const shown = sorted.slice(skip, skip + TREE_PAGE);
  const treeHref = "/" + repo + "/tree/" + encRev + (resolved.path ? "/" + pathTarget(resolved.path) : "");
  const parentPath = resolved.path.includes("/") ? resolved.path.slice(0, resolved.path.lastIndexOf("/")) : "";
  return (
    <>
      <PathCrumbs repo={repo} rev={resolved.rev} path={resolved.path} />
      <Toolbar>
        <a className="nv-pill" href={"/" + repo + "/changeset/" + head.id}>
          {shortId(head.id)}
        </a>
        <span className="nv-name">{firstLine(head.message)}</span>
        <span className="nv-muted">{head.author}</span>
        <Time ms={head.time} now={now} />
        <a className="nv-pill" href={"/" + repo + "/history/" + encRev + (resolved.path ? "/" + pathTarget(resolved.path) : "")}>
          History
        </a>
      </Toolbar>
      <Section title={resolved.path || "Files"} meta={plural(sorted.length, "item")}>
        <Rows>
          {resolved.path !== "" && (
            <Row
              title={
                <a className="nv-row-link" href={"/" + repo + "/tree/" + encRev + (parentPath ? "/" + pathTarget(parentPath) : "")}>
                  <span>..</span>
                  <span className="nv-muted">parent</span>
                </a>
              }
            />
          )}
          {sorted.length === 0 ? (
            <Empty>Empty directory.</Empty>
          ) : (
            shown.map((entry) => {
              const sub = resolved.path ? resolved.path + "/" + entry.name : entry.name;
              const href = "/" + repo + (entry.kind === "dir" ? "/tree/" : "/blob/") + encRev + "/" + pathTarget(sub);
              return (
                <Row
                  key={entry.name}
                  title={
                    <a className="nv-row-link" href={href}>
                      <span className="nv-name">{entry.kind === "dir" ? entry.name + "/" : entry.name}</span>
                      <span className="nv-muted nv-mono">{entry.kind === "dir" ? "dir" : formatBytes(entry.bytes)}</span>
                    </a>
                  }
                />
              );
            })
          )}
        </Rows>
      </Section>
      <Pager href={treeHref} skip={skip} page={TREE_PAGE} total={sorted.length} />
      {readme && <Frame head={<span>{readme.name}</span>} html={raw(readme.html)} lines={readme.lines} />}
    </>
  );
}

function BlobBody(props: { data: RenderedBlob; path: string }) {
  const { data, path } = props;
  const raw = useRaw();
  if (data.kind === "image") {
    return (
      <Frame head={<span>{path}</span>}>
        <img className="nv-img" src={data.rawUrl} alt={path} />
      </Frame>
    );
  }
  if (data.kind === "binary") {
    return (
      <Frame head={<span>{path}</span>}>
        <Empty>
          Binary file ({formatBytes(data.bytes)}). <a href={data.rawUrl} data-instant="off">Download raw</a>
        </Empty>
      </Frame>
    );
  }
  if (data.kind === "large") {
    return (
      <Frame head={<span>{path}</span>}>
        <Empty>
          File too large to highlight inline ({formatBytes(data.bytes)}). <a href={data.rawUrl} data-instant="off">Open raw</a>
        </Empty>
      </Frame>
    );
  }
  return <Frame head={<span>{path}</span>} html={data.html === undefined ? undefined : raw(data.html)} lines={data.lines} />;
}

function AsyncBlobBody(props: { promise: Promise<RenderedBlob>; path: string }) {
  return <BlobBody data={use(props.promise)} path={props.path} />;
}

function BlobView(props: {
  repo: string;
  resolved: ResolvedRef;
  file: Extract<Located, { kind: Exclude<Located["kind"], "dir"> }>;
  rendered: RenderedBlob | Promise<RenderedBlob>;
}) {
  const { repo, resolved, file, rendered } = props;
  const encRev = pathTarget(resolved.rev);
  const encPath = pathTarget(resolved.path);
  const rawUrl = "/api/r/" + repo + "/raw/" + resolved.id + "/" + encPath;
  return (
    <>
      <PathCrumbs repo={repo} rev={resolved.rev} path={resolved.path} />
      <Toolbar>
        <Badge tone="middle">{file.kind}</Badge>
        <span className="nv-muted nv-mono">{formatBytes(file.bytes)}</span>
        <a className="nv-pill" href={rawUrl} data-instant="off">
          Raw
        </a>
        <a className="nv-pill" href={"/" + repo + "/blame/" + encRev + "/" + encPath}>
          Blame
        </a>
        <a className="nv-pill" href={"/" + repo + "/history/" + encRev + "/" + encPath}>
          History
        </a>
      </Toolbar>
      {"then" in rendered ? (
        <Suspense fallback={<Empty>Highlighting {resolved.path}…</Empty>}>
          <AsyncBlobBody promise={rendered} path={resolved.path} />
        </Suspense>
      ) : (
        <BlobBody data={rendered} path={resolved.path} />
      )}
    </>
  );
}

function DiffList(props: { repo: string; id: string; items: RenderedDiffFile[] }) {
  const { repo, id, items } = props;
  const raw = useRaw();
  return (
    <>
      {items.map((item, index) => {
        const tone = item.file.status === "added" ? "agent" : item.file.status === "deleted" ? "accent" : "middle";
        const head = (
          <>
            <Badge tone={tone}>{item.file.status}</Badge>
            <a className="nv-name" href={"/" + repo + "/blob/" + id + "/" + pathTarget(item.file.path)}>
              {item.file.path}
            </a>
            <span className="nv-head-meta nv-muted nv-mono">
              {item.file.status === "deleted" ? formatBytes(item.file.oldBytes) : formatBytes(item.file.newBytes)}
            </span>
          </>
        );
        if (item.html) return <Frame key={item.file.path} id={"f-" + index} head={head} html={raw(item.html)} lines={item.lines} />;
        return (
          <Frame key={item.file.path} id={"f-" + index} head={head}>
            <Empty>{item.note ?? "No diff available."}</Empty>
          </Frame>
        );
      })}
    </>
  );
}

function AsyncDiffList(props: { repo: string; id: string; promise: Promise<RenderedDiffFile[]> }) {
  return <DiffList repo={props.repo} id={props.id} items={use(props.promise)} />;
}

function ChangesetView(props: {
  repo: string;
  diff: DiffResult;
  view: "unified" | "split";
  rendered: RenderedDiffFile[] | Promise<RenderedDiffFile[]>;
  now: number;
}) {
  const { repo, diff, view, rendered, now } = props;
  const cs = diff.changeset;
  const baseHref = "/" + repo + "/changeset/" + cs.id;
  return (
    <>
      <Toolbar>
        <Badge tone="accent">{shortId(cs.id)}</Badge>
        <span>{cs.author}</span>
        <Time ms={cs.time} now={now} />
        {cs.parents.map((parent) => (
          <a key={parent} className="nv-pill" href={"/" + repo + "/changeset/" + parent}>
            parent {shortId(parent)}
          </a>
        ))}
        <a className="nv-pill" href={"/" + repo + "/tree/" + cs.id}>
          Browse files
        </a>
        <a className="nv-pill" data-current={view === "unified"} href={baseHref + "?view=unified"}>
          Unified
        </a>
        <a className="nv-pill" data-current={view === "split"} href={baseHref + "?view=split"}>
          Split
        </a>
      </Toolbar>
      <div className="nv-msg">{cs.message || "(no message)"}</div>
      <Section title="Changed files" meta={plural(cs.files, "file")}>
        <Rows>
          {diff.files.map((file, index) => (
            <Row
              key={file.path}
              title={
                <a className="nv-row-link" href={"#f-" + index}>
                  <span className="nv-name">{file.path}</span>
                  <Badge tone={file.status === "added" ? "agent" : file.status === "deleted" ? "accent" : "middle"}>{file.status}</Badge>
                </a>
              }
            />
          ))}
          {diff.truncated > 0 && <Empty>+{diff.truncated} more files omitted.</Empty>}
        </Rows>
      </Section>
      {"then" in rendered ? (
        <Suspense fallback={<Empty>Rendering {plural(diff.files.length, "file diff")}…</Empty>}>
          <AsyncDiffList repo={repo} id={cs.id} promise={rendered} />
        </Suspense>
      ) : (
        <DiffList repo={repo} id={cs.id} items={rendered} />
      )}
    </>
  );
}

function CommitsView(props: { repo: string; title: string; rev: string; path: string; log: LogResult; now: number }) {
  const { repo, title, rev, path, log, now } = props;
  const encRev = pathTarget(rev);
  return (
    <>
      {path ? <PathCrumbs repo={repo} rev={rev} path={path} /> : null}
      <Section title={title} meta={plural(log.entries.length, "changeset")}>
        <Rows>
          {log.entries.length === 0 ? (
            <Empty>No changesets found.</Empty>
          ) : (
            log.entries.map((entry) => (
              <Row
                key={entry.id}
                title={
                  <a className="nv-row-link" href={"/" + repo + "/changeset/" + entry.id}>
                    <span className="nv-name">{firstLine(entry.message)}</span>
                    <span className="nv-muted nv-mono">{shortId(entry.id)}</span>
                  </a>
                }
                meta={
                  <>
                    <span>{entry.author}</span>
                    <span>{plural(entry.files, "file")}</span>
                    <Time ms={entry.time} now={now} />
                    {path ? (
                      <a href={"/" + repo + "/blob/" + entry.id + "/" + pathTarget(path)}>view file</a>
                    ) : (
                      <a href={"/" + repo + "/tree/" + entry.id}>tree</a>
                    )}
                  </>
                }
              />
            ))
          )}
        </Rows>
      </Section>
      {log.next && !path && (
        <Toolbar>
          <a className="nv-pill" href={"/" + repo + "/commits/" + encRev + "?cursor=" + log.next}>
            Older changesets
          </a>
        </Toolbar>
      )}
    </>
  );
}

function RefsView(props: { repo: string; refs: { name: string; id: string }[]; skip: number }) {
  const { repo, skip } = props;
  const refs = props.refs.slice(skip, skip + REFS_PAGE);
  return (
    <>
    <Section title="Refs" meta={plural(props.refs.length, "ref")}>
      <Rows>
        {refs.length === 0 ? (
          <Empty>No refs in this repository.</Empty>
        ) : (
          refs.map((ref) => (
            <Row
              key={ref.name}
              title={
                <a className="nv-row-link" href={"/" + repo + "/tree/" + pathTarget(ref.name)}>
                  <span className="nv-name">{ref.name}</span>
                  <span className="nv-muted nv-mono">{shortId(ref.id)}</span>
                </a>
              }
              meta={
                <>
                  <a href={"/" + repo + "/changeset/" + ref.id}>head {shortId(ref.id)}</a>
                  <a href={"/" + repo + "/commits/" + pathTarget(ref.name)}>commits</a>
                </>
              }
            />
          ))
        )}
      </Rows>
    </Section>
    <Pager href={"/" + repo + "/refs"} skip={skip} page={REFS_PAGE} total={props.refs.length} />
    </>
  );
}

function blameRowsHtml(repo: string, blame: BlameResult, lines: string[], now: number): string {
  const starts = new Map<number, Summary | undefined>();
  for (const range of blame.ranges) {
    const start = Math.max(0, range.start);
    if (start < Math.min(lines.length, range.end)) starts.set(start, blame.changesets[range.id]);
  }
  let rows = "";
  for (let index = 0; index < lines.length; index++) {
    rows += starts.has(index) ? "<tr data-group><td>" : "<tr><td>";
    const changeset = starts.get(index);
    if (changeset !== undefined) {
      rows += '<a href="/' + repo + "/changeset/" + changeset.id + '">' + shortId(changeset.id) + "</a> " + escapeHtml(changeset.author) + " " + escapeHtml(ago(changeset.time, now));
    }
    rows += "<td>" + (index + 1) + "<td>" + (lines[index] || " ");
  }
  return rows;
}

function BlameView(props: {
  repo: string;
  resolved: ResolvedRef;
  blame: BlameResult;
  lines: string[];
  style: string;
  clipped: boolean;
  now: number;
}) {
  const { repo, resolved, blame, lines, style, clipped, now } = props;
  const raw = useRaw();
  const encRev = pathTarget(resolved.rev);
  const encPath = pathTarget(resolved.path);
  return (
    <>
      <PathCrumbs repo={repo} rev={resolved.rev} path={resolved.path} />
      <Toolbar>
        <a className="nv-pill" href={"/" + repo + "/blob/" + encRev + "/" + encPath}>
          Code
        </a>
        <a className="nv-pill" href={"/" + repo + "/history/" + encRev + "/" + encPath}>
          History
        </a>
        <span className="nv-muted">{clipped ? "first " + plural(lines.length, "line") + " as plain text, file too large to highlight" : plural(lines.length, "line")}</span>
      </Toolbar>
      <Frame head={<span>Blame: {resolved.path}</span>} lines={lines.length}>
        <div className="nv-blame-wrap">
          {style !== "" && <style dangerouslySetInnerHTML={{ __html: raw(style) }} />}
          <table className="nv-blame">
            <tbody dangerouslySetInnerHTML={{ __html: raw(blameRowsHtml(repo, blame, lines, now)) }} />
          </table>
        </div>
      </Frame>
    </>
  );
}

async function renderBlobContent(repo: Repo, id: string, path: string, file: Extract<Located, { kind: Exclude<Located["kind"], "dir"> }>, edge?: EdgeHandle): Promise<RenderedBlob> {
  const rawUrl = "/api/r/" + repo.name + "/raw/" + id + "/" + pathTarget(path);
  if (IMAGE_EXT.test(path)) return { kind: "image", rawUrl, bytes: file.bytes };
  if (file.bytes > BLOB_RENDER_BYTES_MAX) return { kind: "large", rawUrl, bytes: file.bytes };
  const held = await recallFileHtml(path, file.hash, edge);
  if (held !== undefined) return { kind: "code", html: held.html, lines: held.lines, rawUrl, bytes: file.bytes };
  const bytes = await repo.blob(file.hash);
  if (isBinaryBytes(bytes)) return { kind: "binary", rawUrl, bytes: file.bytes };
  if (!withinHighlightBounds(bytes)) {
    const plain = plainFileHtml(bytes, rawUrl);
    return { kind: "code", html: plain.html, lines: plain.lines, rawUrl, bytes: file.bytes };
  }
  const text = utf8.decode(bytes);
  const html = await renderFileHtml(path, text, file.hash, edge);
  return { kind: "code", html, lines: text.split("\n").length, rawUrl, bytes: file.bytes };
}

async function renderDiffFiles(repo: Repo, files: DiffFile[], view: "unified" | "split", edge?: EdgeHandle): Promise<RenderedDiffFile[]> {
  const capped = files.slice(0, DIFF_FILES_HIGHLIGHT_MAX);
  const loaded = await parallel(capped, BLOB_FETCH_PARALLEL, async (file): Promise<RenderedDiffFile | { file: DiffFile; held: RenderedDiff } | { file: DiffFile; oldText: string; newText: string }> => {
    if (file.status === "mode") return { file, html: null, note: "Mode changed to " + file.kind + ".", lines: 1 };
    if (file.oldBytes > DIFF_FILE_BYTES_MAX || file.newBytes > DIFF_FILE_BYTES_MAX) {
      return { file, html: null, note: "Large file diff omitted (" + formatBytes(Math.max(file.oldBytes, file.newBytes)) + ").", lines: 2 };
    }
    const held = await recallDiffHtml(file.path, file.oldBlob, file.newBlob, view, edge);
    if (held !== undefined) return { file, held };
    const [oldBytes, newBytes] = await Promise.all([
      file.oldBlob ? repo.blob(file.oldBlob) : Promise.resolve(null),
      file.newBlob ? repo.blob(file.newBlob) : Promise.resolve(null),
    ]);
    if ((oldBytes && isBinaryBytes(oldBytes)) || (newBytes && isBinaryBytes(newBytes))) {
      return { file, html: null, note: "Binary file changed.", lines: 2 };
    }
    return { file, oldText: oldBytes ? utf8.decode(oldBytes) : "", newText: newBytes ? utf8.decode(newBytes) : "" };
  });
  const rendered: RenderedDiffFile[] = [];
  let budget = DIFF_PAGE_LINES_MAX;
  for (const item of loaded) {
    let file: DiffFile;
    let oldText = "";
    let newText = "";
    let lines: number;
    let changed: number;
    if ("held" in item) {
      file = item.file;
      lines = item.held.lines;
      changed = item.held.changed;
    } else if ("oldText" in item) {
      file = item.file;
      oldText = item.oldText;
      newText = item.newText;
      lines = Math.max(oldText.split("\n").length, newText.split("\n").length);
      changed = changedLineSpan(oldText, newText);
    } else {
      rendered.push(item);
      continue;
    }
    if (changed > DIFF_FILE_LINES_MAX) {
      rendered.push({ file, html: null, note: "Diff too large to display inline (" + plural(changed, "changed line") + ").", lines: 2 });
    } else if (changed > budget) {
      rendered.push({ file, html: null, note: "Diff omitted: this page already shows " + DIFF_PAGE_LINES_MAX + " changed lines.", lines: 2 });
    } else {
      budget -= changed;
      const html =
        "held" in item
          ? item.held.html
          : await renderDiffHtml({ name: file.path, contents: oldText }, { name: file.path, contents: newText }, view, { oldBlob: file.oldBlob, newBlob: file.newBlob, lines, changed }, edge);
      rendered.push({ file, html, note: null, lines });
    }
  }
  for (const file of files.slice(DIFF_FILES_HIGHLIGHT_MAX)) {
    rendered.push({ file, html: null, note: "Diff omitted beyond first " + DIFF_FILES_HIGHLIGHT_MAX + " files.", lines: 1 });
  }
  return rendered;
}

async function streamHtml(
  element: ReactNode,
  meta: PageMeta,
  isFragment: boolean,
  status: number,
  cacheControl: string,
  extraHeaders: Record<string, string> = {},
): Promise<Response> {
  const raws = new RawHtml();
  const page = isFragment ? <Chrome meta={meta}>{element}</Chrome> : <Document meta={meta}>{element}</Document>;
  const stream = styled(await renderToReadableStream(<RawContext.Provider value={raws}>{page}</RawContext.Provider>), isFragment, SHELL_END, raws);
  const headers = new Headers({
    "content-type": "text/html; charset=utf-8",
    "cache-control": cacheControl,
    vary: extraHeaders.vary ? FRAGMENT_HEADER + ", " + extraHeaders.vary : FRAGMENT_HEADER,
  });
  for (const [k, v] of Object.entries(extraHeaders)) if (k.toLowerCase() !== "vary") headers.set(k, v);
  if (isFragment) {
    headers.set(FRAGMENT_HEADER, "1");
    headers.set(TITLE_HEADER, encodeURIComponent(meta.title));
  } else if (!headers.has("link")) headers.set("link", LINK_HEADER);
  return new Response(stream, { status, headers });
}

async function laneTotal(env: UiEnv, origin: string, repo: string, seen: number): Promise<number> {
  const hit = await caches.default.match(new Request(origin + "/" + repo + LANES_KEY)).catch(() => undefined);
  const cached = hit ? Number(await hit.text()) : Number.NaN;
  const configured = Number(env.LANES ?? 1);
  const lanes = Number.isInteger(cached) && cached >= 1 ? cached : Number.isInteger(configured) && configured >= 1 ? configured : 1;
  return Math.min(LANES_MAX, Math.max(lanes, seen));
}

function emptyRepoSnapshot(repoName: string, now: number): Snapshot {
  return {
    type: "hello",
    repo: repoName,
    heads: {},
    feed: [],
    series: { lands: [], rebased: [], conflicts: [], refused: [] },
    agents: 0,
    lanes: [],
    now,
  };
}

export async function handlePage(request: Request, env: UiEnv, context: ExecutionContext, inner: Inner): Promise<Response> {
  const url = new URL(request.url);
  const edge: EdgeHandle | undefined = request.headers.has("authorization") ? undefined : { origin: url.origin, waitUntil: (promise) => context.waitUntil(promise) };
  const isFragment = request.headers.get(FRAGMENT_HEADER) === "1";
  const parts = url.pathname.split("/").filter(Boolean).map((segment) => {
    try {
      return decodeURIComponent(segment);
    } catch {
      return segment;
    }
  });

  try {
    if (parts.length === 0) {
      return await serveCachedSsr(request, context, url, isFragment, false, DEFAULT_VARY, async () => {
        const snapshot = await hubSnapshot(env, HUB_CACHE_TTL_MS, context, HUB_STALE_MS);
        const globalSeries = combineRates(snapshot.repos);
        const meta: PageMeta = {
          title: "nanoversion",
          crumbs: [],
          nav: null,
          livePath: "/api/live",
          mode: "hub",
          series: JSON.stringify(globalSeries),
        };
        return streamHtml(<HubView snapshot={snapshot} />, meta, isFragment, 200, SSR_CACHE_CONTROL);
      });
    }

    const repoName = parts[0];
    if (!REPO_NAME.test(repoName)) throw new ApiError(404, "not found");
    const repo = new Repo(repoName, url.origin, inner, request.headers.get("authorization"));
    const view = parts.length === 1 ? "live" : parts[1];
    const rest = parts.slice(2);

    if (view === "live" || view === "activity") {
      return await serveCachedSsr(request, context, url, isFragment, false, DEFAULT_VARY, async () => {
        const now = Date.now();
        const presence = await lookupRepoPresence(env, repoName);
        let snapshot = emptyRepoSnapshot(repoName, now);
        const mergedHeads: Record<string, string> = {};
        if (presence.hub !== null) Object.assign(mergedHeads, presence.hub.heads);
        if (presence.exists) {
          const stub = env.REPOS.get(env.REPOS.idFromName(repoName));
          const liveResp = await stub.fetch(new Request(url.origin + "/" + repoName + LIVE_PATH)).catch(() => null);
          if (liveResp !== null && liveResp.ok) {
            snapshot = (await liveResp.json()) as Snapshot;
            Object.assign(mergedHeads, snapshot.heads);
          } else {
            await liveResp?.body?.cancel();
          }
          if (Object.keys(mergedHeads).length === 0) {
            const mainId = await repo.ref("main").catch(() => null);
            if (mainId !== null) mergedHeads.main = mainId;
          }
        }
        const refs = headsToRefs(mergedHeads);
        const defRef = pickDefaultRef(refs)?.name ?? "main";
        const lanes = await laneTotal(env, url.origin, repoName, snapshot.lanes?.length ?? 0);
        const meta: PageMeta = {
          title: repoName + " · nanoversion",
          crumbs: [{ href: "/" + repoName, label: repoName }],
          nav: repoNav(repoName, "/" + repoName, defRef),
          livePath: "/api/r/" + repoName + "/live",
          mode: "repo",
          series: JSON.stringify(snapshot.series),
        };
        return streamHtml(<RepoLiveView repo={repoName} snapshot={snapshot} refs={refs} lanes={lanes} />, meta, isFragment, 200, SSR_CACHE_CONTROL);
      });
    }

    if (view === "changeset") {
      const id = rest[0] ?? "";
      if (!HEX.test(id)) throw new ApiError(400, "invalid changeset id");
      const { view: diffView, explicit } = detectDiffView(request, url);
      const vary = explicit ? FRAGMENT_HEADER : DEVICE_VARY;
      return await serveCachedSsr(request, context, url, isFragment, true, vary, async () => {
        const now = Date.now();
        const [diff, presence] = await Promise.all([diffData(repo, id), lookupRepoPresence(env, repoName)]);
        const defRef = pickDefaultRefName(presence.hub?.heads);
        const diffsPromise = renderDiffFiles(repo, diff.files, diffView, edge);
        const rendered = isFragment ? await diffsPromise : diffsPromise;
        const meta: PageMeta = {
          title: shortId(id) + " · " + repoName + " · nanoversion",
          crumbs: [
            { href: "/" + repoName, label: repoName },
            { href: "/" + repoName + "/changeset/" + id, label: shortId(id) },
          ],
          nav: repoNav(repoName, "/" + repoName + "/commits/" + pathTarget(defRef), defRef),
          livePath: "/api/r/" + repoName + "/live",
          mode: "static",
        };
        return streamHtml(<ChangesetView repo={repoName} diff={diff} view={diffView} rendered={rendered} now={now} />, meta, isFragment, 200, IMMUTABLE, CODE_HEADERS);
      });
    }

    if (view === "refs") {
      return await serveCachedSsr(request, context, url, isFragment, false, DEFAULT_VARY, async () => {
        const presence = await lookupRepoPresence(env, repoName);
        let refs: { name: string; id: string }[] = [];
        if (presence.exists) {
          const mergedHeads: Record<string, string> = {};
          if (presence.hub !== null) Object.assign(mergedHeads, presence.hub.heads);
          const stub = env.REPOS.get(env.REPOS.idFromName(repoName));
          const liveResp = await stub.fetch(new Request(url.origin + "/" + repoName + "/v1/ui/live")).catch(() => null);
          if (liveResp !== null && liveResp.ok) {
            const snap = (await liveResp.json()) as Snapshot;
            Object.assign(mergedHeads, snap.heads);
          } else {
            await liveResp?.body?.cancel();
          }
          refs = headsToRefs(mergedHeads);
          if (refs.length === 0) refs = sortRefs(await repo.refs().catch(() => []));
        }
        const defRef = pickDefaultRef(refs)?.name ?? "main";
        const meta: PageMeta = {
          title: "Refs · " + repoName + " · nanoversion",
          crumbs: [
            { href: "/" + repoName, label: repoName },
            { href: "/" + repoName + "/refs", label: "refs" },
          ],
          nav: repoNav(repoName, "/" + repoName + "/refs", defRef),
          livePath: "/api/r/" + repoName + "/live",
          mode: "static",
        };
        return streamHtml(<RefsView repo={repoName} refs={refs} skip={skipOf(url)} />, meta, isFragment, 200, SSR_CACHE_CONTROL);
      });
    }

    if (view === "commits") {
      const immutable = rest.length > 0 && HEX.test(rest[0]);
      return await serveCachedSsr(request, context, url, isFragment, immutable, DEFAULT_VARY, async () => {
        const now = Date.now();
        const resolved = await resolveRef(env, repo, rest);
        const cursorParam = url.searchParams.get("cursor") ?? url.searchParams.get("before");
        const startId = cursorParam && HEX.test(cursorParam) ? cursorParam : resolved.id;
        const log = await logData(repo, startId, LOG_PAGE);
        const navRef = resolved.ref ?? "main";
        const meta: PageMeta = {
          title: "Commits · " + resolved.rev + " · " + repoName + " · nanoversion",
          crumbs: [
            { href: "/" + repoName, label: repoName },
            { href: "/" + repoName + "/commits/" + pathTarget(resolved.rev), label: "commits" },
          ],
          nav: repoNav(repoName, "/" + repoName + "/commits/" + pathTarget(navRef), navRef),
          livePath: "/api/r/" + repoName + "/live",
          mode: "static",
        };
        const cache = resolved.ref === null ? IMMUTABLE : SSR_CACHE_CONTROL;
        return streamHtml(<CommitsView repo={repoName} title={"Commits on " + resolved.rev} rev={resolved.rev} path="" log={log} now={now} />, meta, isFragment, 200, cache);
      });
    }

    if (view === "history") {
      const immutable = rest.length > 0 && HEX.test(rest[0]);
      return await serveCachedSsr(request, context, url, isFragment, immutable, DEFAULT_VARY, async () => {
        const now = Date.now();
        const resolved = await resolveRef(env, repo, rest);
        const log = await historyData(repo, resolved.id, resolved.path, HISTORY_PAGE);
        const navRef = resolved.ref ?? "main";
        const meta: PageMeta = {
          title: "History · " + (resolved.path || resolved.rev) + " · " + repoName + " · nanoversion",
          crumbs: [
            { href: "/" + repoName, label: repoName },
            { href: "/" + repoName + "/history/" + pathTarget(resolved.rev) + (resolved.path ? "/" + pathTarget(resolved.path) : ""), label: "history" },
          ],
          nav: repoNav(repoName, "/" + repoName + "/commits/" + pathTarget(navRef), navRef),
          livePath: "/api/r/" + repoName + "/live",
          mode: "static",
        };
        const cache = resolved.ref === null ? IMMUTABLE : SSR_CACHE_CONTROL;
        return streamHtml(
          <CommitsView repo={repoName} title={"History of " + (resolved.path || resolved.rev)} rev={resolved.rev} path={resolved.path} log={log} now={now} />,
          meta,
          isFragment,
          200,
          cache,
        );
      });
    }

    if (view === "tree" || view === "blob") {
      const immutable = rest.length > 0 && HEX.test(rest[0]);
      return await serveCachedSsr(request, context, url, isFragment, immutable, DEFAULT_VARY, async () => {
        const now = Date.now();
        const resolved = await resolveRef(env, repo, rest);
        const located = await entryData(repo, resolved.id, resolved.path);
        const navRef = resolved.ref ?? "main";
        const cache = resolved.ref === null ? IMMUTABLE : SSR_CACHE_CONTROL;
        if (located.kind === "dir") {
          const head = await repo.changeset(resolved.id);
          const readmeEntry = located.entries.find((e) => e.kind !== "dir" && README_NAME.test(e.name) && e.bytes <= 256 * 1024);
          let readme: { name: string; html: string; lines: number } | null = null;
          const readmeHeld = readmeEntry ? await recallFileHtml(readmeEntry.name, readmeEntry.hash, edge) : undefined;
          if (readmeEntry && readmeHeld) {
            readme = { name: readmeEntry.name, html: readmeHeld.html, lines: readmeHeld.lines };
          } else if (readmeEntry) {
            const bytes = await repo.blob(readmeEntry.hash);
            if (!isBinaryBytes(bytes)) {
              if (withinHighlightBounds(bytes)) {
                const text = utf8.decode(bytes);
                readme = { name: readmeEntry.name, html: await renderFileHtml(readmeEntry.name, text, readmeEntry.hash, edge), lines: text.split("\n").length };
              } else {
                const plain = plainFileHtml(bytes, "/api/r/" + repoName + "/raw/" + resolved.id + "/" + pathTarget(resolved.path ? resolved.path + "/" + readmeEntry.name : readmeEntry.name));
                readme = { name: readmeEntry.name, html: plain.html, lines: plain.lines };
              }
            }
          }
          const meta: PageMeta = {
            title: (resolved.path ? resolved.path + " · " : "") + repoName + " · nanoversion",
            crumbs: [
              { href: "/" + repoName, label: repoName },
              { href: "/" + repoName + "/tree/" + pathTarget(resolved.rev), label: resolved.rev },
            ],
            nav: repoNav(repoName, "/" + repoName + "/tree/" + pathTarget(navRef), navRef),
            livePath: "/api/r/" + repoName + "/live",
            mode: "static",
          };
          return streamHtml(
            <TreeView repo={repoName} resolved={resolved} dir={located} head={{ id: head.id, parents: head.parents, author: head.author, message: head.message, time: head.time, files: head.changes.length, paths: [] }} readme={readme} skip={skipOf(url)} now={now} />,
            meta,
            isFragment,
            200,
            cache,
            readme ? CODE_HEADERS : {},
          );
        }
        const blobPromise = renderBlobContent(repo, resolved.id, resolved.path, located, edge);
        const rendered = isFragment ? await blobPromise : blobPromise;
        const meta: PageMeta = {
          title: resolved.path + " · " + repoName + " · nanoversion",
          crumbs: [
            { href: "/" + repoName, label: repoName },
            { href: "/" + repoName + "/tree/" + pathTarget(resolved.rev), label: resolved.rev },
          ],
          nav: repoNav(repoName, "/" + repoName + "/tree/" + pathTarget(navRef), navRef),
          livePath: "/api/r/" + repoName + "/live",
          mode: "static",
        };
        return streamHtml(<BlobView repo={repoName} resolved={resolved} file={located} rendered={rendered} />, meta, isFragment, 200, cache, CODE_HEADERS);
      });
    }

    if (view === "blame") {
      const immutable = rest.length > 0 && HEX.test(rest[0]);
      return await serveCachedSsr(request, context, url, isFragment, immutable, DEFAULT_VARY, async () => {
        const now = Date.now();
        const resolved = await resolveRef(env, repo, rest);
        if (resolved.path === "") throw new ApiError(400, "blame requires a file path");
        const located = await entryData(repo, resolved.id, resolved.path);
        if (located.kind === "dir") throw new ApiError(400, "cannot blame a directory");
        if (located.bytes > BLOB_RENDER_BYTES_MAX) throw new ApiError(413, "file too large to blame inline (" + formatBytes(located.bytes) + ")");
        const [blame, held] = await Promise.all([
          blameData(repo, resolved.id, resolved.path),
          recallBlameLines(resolved.path, located.hash, edge).then(async (lines) => lines ?? (await repo.blob(located.hash))),
        ]);
        let lines: string[];
        let style: string;
        let clipped = false;
        if (held instanceof Uint8Array) {
          if (isBinaryBytes(held)) throw new ApiError(400, "cannot blame a binary file");
          ({ lines, style, clipped } = blameLinesHtml(resolved.path, held, located.hash, edge));
        } else {
          ({ lines, style } = held);
        }
        const navRef = resolved.ref ?? "main";
        const meta: PageMeta = {
          title: "Blame · " + resolved.path + " · " + repoName + " · nanoversion",
          crumbs: [
            { href: "/" + repoName, label: repoName },
            { href: "/" + repoName + "/blame/" + pathTarget(resolved.rev) + "/" + pathTarget(resolved.path), label: "blame" },
          ],
          nav: repoNav(repoName, "/" + repoName + "/tree/" + pathTarget(navRef), navRef),
          livePath: "/api/r/" + repoName + "/live",
          mode: "static",
        };
        const cache = resolved.ref === null ? IMMUTABLE : SSR_CACHE_CONTROL;
        return streamHtml(<BlameView repo={repoName} resolved={resolved} blame={blame} lines={lines} style={style} clipped={clipped} now={now} />, meta, isFragment, 200, cache);
      });
    }

    throw new ApiError(404, "no page " + view);
  } catch (error) {
    const status = error instanceof ApiError ? error.status : 500;
    const message = error instanceof Error ? error.message : String(error);
    const meta: PageMeta = {
      title: status + " · nanoversion",
      crumbs: [],
      nav: null,
      livePath: "",
      mode: "static",
    };
    return streamHtml(<Empty>{status}: {message}</Empty>, meta, isFragment, status, FRESH);
  }
}
