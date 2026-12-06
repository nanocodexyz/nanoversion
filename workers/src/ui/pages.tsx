import { type ReactNode, Suspense, use } from "react";
import { renderToReadableStream } from "react-dom/server";
import { styles as siteStyles } from "nds/site";
import { Badge, Bar, type Crumb, Empty, Frame, Land, type LandItem, Main, More, Nav, Repo as RepoCard, type RepoItem, Repos, Row, Rows, Section, Sparkline, Stat, Stats, Stream, Time, Toolbar, ago, plural, rate } from "nds/swarm";
import { CLIENT_SCRIPT, CRITICAL_CSS, FONT_HREF } from "./assets";
import { ApiError, type BlameResult, type DiffFile, type DiffResult, HEX, type Inner, type Located, type LogResult, REPO_NAME, Repo, type Summary, type UiEnv, blameData, diffData, entryData, historyData, hubSnapshot, logData, parallel, pathTarget } from "./api";
import { highlightLinesHtml, isBinaryBytes, renderDiffHtml, renderFileHtml } from "./highlight";
import { type HubSnapshot, type RepoRecord } from "./hub";
import { type LandEvent, type Snapshot } from "./live";

const FRAGMENT_HEADER = "x-nds-fragment";
const TITLE_HEADER = "x-nds-title";
const IMMUTABLE = "public, max-age=31536000, immutable";
const FRESH = "no-store";
const MOBILE_UA = /Mobile|Android|iPhone|iPod|Mobi/i;
const IMAGE_EXT = /\.(png|jpe?g|gif|webp|avif|ico|svg)$/i;
const README_NAME = /^readme(\.(md|markdown|txt|rst))?$/i;
const BLOB_RENDER_BYTES_MAX = 512 * 1024;
const DIFF_FILE_BYTES_MAX = 512 * 1024;
const DIFF_FILES_HIGHLIGHT_MAX = 40;
const BLOB_FETCH_PARALLEL = 12;
const LOG_PAGE = 40;
const HISTORY_PAGE = 60;
const ASSET_VER = CLIENT_SCRIPT.slice(CLIENT_SCRIPT.lastIndexOf("-") + 1, CLIENT_SCRIPT.lastIndexOf(".")) || "1";
const utf8 = new TextDecoder("utf-8", { fatal: false, ignoreBOM: true });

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

function toRepoItem(record: RepoRecord): RepoItem {
  return {
    href: "/" + record.name,
    lands: record.lands,
    last: record.last ? { author: record.last.author, message: firstLine(record.last.message) } : null,
    name: record.name,
    rates: record.rates ?? [],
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

function pickDefaultRef(refs: { name: string; id: string }[]): { name: string; id: string } | null {
  return refs.find((r) => r.name === "main") ?? refs.find((r) => r.name === "master") ?? refs[0] ?? null;
}

async function resolveRef(repo: Repo, rest: string[]): Promise<ResolvedRef> {
  const refs = await repo.refs();
  if (rest.length === 0) {
    const def = pickDefaultRef(refs);
    if (!def) throw new ApiError(404, "repository has no refs");
    return { ref: def.name, id: def.id, path: "", rev: def.name };
  }
  if (HEX.test(rest[0])) {
    return { ref: null, id: rest[0], path: rest.slice(1).join("/"), rev: rest[0] };
  }
  const sorted = [...refs].sort((a, b) => b.name.length - a.name.length);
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

function detectDiffView(request: Request, url: URL): { view: "unified" | "split"; explicit: boolean } {
  const param = url.searchParams.get("view");
  if (param === "unified" || param === "split") return { view: param, explicit: true };
  const chMobile = request.headers.get("sec-ch-ua-mobile");
  if (chMobile === "?1") return { view: "unified", explicit: false };
  const ua = request.headers.get("user-agent") ?? "";
  return { view: MOBILE_UA.test(ua) ? "unified" : "split", explicit: false };
}

function PageBox(props: { meta: PageMeta; children: ReactNode }) {
  const { meta, children } = props;
  return (
    <Main>
      <div
        data-page=""
        data-mode={meta.mode}
        data-live-path={meta.livePath}
        data-crumbs={JSON.stringify(meta.crumbs)}
        data-nav={meta.nav ? JSON.stringify(meta.nav) : undefined}
        data-series={meta.series}
        style={{ display: "contents" }}
      >
        {children}
      </div>
    </Main>
  );
}

function Document(props: { meta: PageMeta; children: ReactNode }) {
  const { meta, children } = props;
  const dummyNav: NavSpec = meta.nav ?? { current: "", items: [{ href: "/", label: "" }] };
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
        <link rel="preload" href={FONT_HREF} as="font" type="font/woff2" crossOrigin="anonymous" />
        <style dangerouslySetInnerHTML={{ __html: CRITICAL_CSS }} />
        <link rel="modulepreload" href={CLIENT_SCRIPT} />
      </head>
      <body className={siteStyles.body().className}>
        <Bar home={{ href: "/", label: "nanoversion" }} crumbs={meta.crumbs} />
        <div style={meta.nav ? undefined : { display: "none" }}>
          <Nav current={dummyNav.current} items={dummyNav.items} label="repository" />
        </div>
        <div id="view">
          <PageBox meta={meta}>{children}</PageBox>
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
  const totalLands = snapshot.repos.reduce((sum, r) => sum + r.lands, 0);
  const globalSeries = combineRates(snapshot.repos);
  const recent = [...snapshot.feed].reverse();
  return (
    <>
      <Stats>
        <Stat label="Repositories" slot="repos" value={snapshot.repos.length.toLocaleString("en-US")} />
        <Stat label="Total lands" slot="lands" value={totalLands.toLocaleString("en-US")} />
        <Stat label="Lands / s" slot="rate" tone="agent" value={rate(avgRate(globalSeries))}>
          <Sparkline label="global lands per second" slot="spark" values={globalSeries} />
        </Stat>
        <Stat label="Stream" tone="accent" value="live" />
      </Stats>
      <Section title="Repositories" meta={plural(snapshot.repos.length, "repo")}>
        <Repos>
          {snapshot.repos.length === 0 ? (
            <li data-empty="" style={{ listStyle: "none" }}>
              <Empty>No repositories yet. Push with nv write to start streaming.</Empty>
            </li>
          ) : (
            snapshot.repos.map((record) => (
              <div key={record.name} data-lands={record.lands} style={{ display: "contents" }}>
                <RepoCard repo={toRepoItem(record)} now={now} />
              </div>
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
              <div key={land.id} data-id={land.id} style={{ display: "contents" }}>
                <Land land={toLandItem(land, true)} now={now} />
              </div>
            ))
          )}
        </Stream>
      </Section>
      <LandTemplates showRepo now={now} />
      <RepoTemplate now={now} />
    </>
  );
}

function RepoLiveView(props: { repo: string; snapshot: Snapshot; refs: { name: string; id: string }[] }) {
  const { repo, snapshot, refs } = props;
  const now = snapshot.now;
  const landsPerMin = snapshot.series.lands.reduce((a, b) => a + b, 0);
  const rebasedPerMin = snapshot.series.rebased.reduce((a, b) => a + b, 0);
  const conflictsPerMin = snapshot.series.conflicts.reduce((a, b) => a + b, 0);
  const rebasedPct = landsPerMin > 0 ? Math.round((rebasedPerMin / landsPerMin) * 100) + "%" : "0%";
  const recent = [...snapshot.feed].reverse();
  const heads = refs.length > 0 ? refs : Object.entries(snapshot.heads).map(([name, id]) => ({ name, id }));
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
              <Empty>No lands recorded yet for {repo}.</Empty>
            </li>
          ) : (
            recent.map((land) => (
              <div key={land.id} data-id={land.id} style={{ display: "contents" }}>
                <Land land={toLandItem(land, false)} now={now} />
              </div>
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

function TreeView(props: {
  repo: string;
  resolved: ResolvedRef;
  dir: Extract<Located, { kind: "dir" }>;
  head: Summary;
  readme: { name: string; html: string; lines: number } | null;
  now: number;
}) {
  const { repo, resolved, dir, head, readme, now } = props;
  const encRev = pathTarget(resolved.rev);
  const sorted = [...dir.entries].sort((a, b) => {
    if (a.kind === "dir" && b.kind !== "dir") return -1;
    if (a.kind !== "dir" && b.kind === "dir") return 1;
    return a.name.localeCompare(b.name);
  });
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
      <Section title={resolved.path || "Files"} meta={plural(sorted.length, "entry")}>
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
            sorted.map((entry) => {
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
      {readme && <Frame head={<span>{readme.name}</span>} html={readme.html} lines={readme.lines} />}
    </>
  );
}

function BlobBody(props: { data: RenderedBlob; path: string }) {
  const { data, path } = props;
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
  return <Frame head={<span>{path}</span>} html={data.html} lines={data.lines} />;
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
        if (item.html) return <Frame key={item.file.path} id={"f-" + index} head={head} html={item.html} lines={item.lines} />;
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
  const cs = diff.full;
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
      <Section title="Changed files" meta={plural(cs.changes.length, "file")}>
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

function RefsView(props: { repo: string; refs: { name: string; id: string }[] }) {
  const { repo, refs } = props;
  return (
    <Section title="Refs" meta={plural(refs.length, "ref")}>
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
  );
}

function BlameView(props: {
  repo: string;
  resolved: ResolvedRef;
  blame: BlameResult;
  lines: string[];
  now: number;
}) {
  const { repo, resolved, blame, lines, now } = props;
  const encRev = pathTarget(resolved.rev);
  const encPath = pathTarget(resolved.path);
  const lineOwner: { id: string; groupStart: boolean }[] = new Array(lines.length);
  for (const range of blame.ranges) {
    const start = Math.max(0, range.start);
    const end = Math.min(lines.length, range.end);
    for (let i = start; i < end; i++) lineOwner[i] = { id: range.id, groupStart: i === start };
  }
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
        <span className="nv-muted">{plural(lines.length, "line")}</span>
      </Toolbar>
      <Frame head={<span>Blame: {resolved.path}</span>} lines={lines.length}>
        <div className="nv-blame-wrap">
          <table className="nv-blame">
            <tbody>
              {lines.map((html, index) => {
                const owner = lineOwner[index];
                const cs = owner ? blame.changesets[owner.id] : undefined;
                return (
                  <tr key={index} data-group={owner?.groupStart ? "" : undefined}>
                    <td className="nv-blame-meta">
                      {owner?.groupStart && cs ? (
                        <>
                          <a href={"/" + repo + "/changeset/" + cs.id}>{shortId(cs.id)}</a>{" "}
                          <span>{cs.author}</span>{" "}
                          <span className="nv-muted">{ago(cs.time, now)}</span>
                        </>
                      ) : null}
                    </td>
                    <td className="nv-blame-ln">{index + 1}</td>
                    <td className="nv-blame-code" dangerouslySetInnerHTML={{ __html: html || " " }} />
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      </Frame>
    </>
  );
}

async function renderBlobContent(repo: Repo, id: string, path: string, file: Extract<Located, { kind: Exclude<Located["kind"], "dir"> }>): Promise<RenderedBlob> {
  const rawUrl = "/api/r/" + repo.name + "/raw/" + id + "/" + pathTarget(path);
  if (IMAGE_EXT.test(path)) return { kind: "image", rawUrl, bytes: file.bytes };
  if (file.bytes > BLOB_RENDER_BYTES_MAX) return { kind: "large", rawUrl, bytes: file.bytes };
  const bytes = await repo.blob(file.hash);
  if (isBinaryBytes(bytes)) return { kind: "binary", rawUrl, bytes: file.bytes };
  const text = utf8.decode(bytes);
  const lines = text.split("\n").length;
  const html = await renderFileHtml(path, text);
  return { kind: "code", html, lines, rawUrl, bytes: file.bytes };
}

async function renderDiffFiles(repo: Repo, files: DiffFile[], view: "unified" | "split"): Promise<RenderedDiffFile[]> {
  const capped = files.slice(0, DIFF_FILES_HIGHLIGHT_MAX);
  const rendered = await parallel(capped, BLOB_FETCH_PARALLEL, async (file): Promise<RenderedDiffFile> => {
    if (file.status === "mode") return { file, html: null, note: "Mode changed to " + file.kind + ".", lines: 1 };
    if (file.oldBytes > DIFF_FILE_BYTES_MAX || file.newBytes > DIFF_FILE_BYTES_MAX) {
      return { file, html: null, note: "Large file diff omitted (" + formatBytes(Math.max(file.oldBytes, file.newBytes)) + ").", lines: 2 };
    }
    const [oldBytes, newBytes] = await Promise.all([
      file.oldBlob ? repo.blob(file.oldBlob) : Promise.resolve(null),
      file.newBlob ? repo.blob(file.newBlob) : Promise.resolve(null),
    ]);
    if ((oldBytes && isBinaryBytes(oldBytes)) || (newBytes && isBinaryBytes(newBytes))) {
      return { file, html: null, note: "Binary file changed.", lines: 2 };
    }
    const oldText = oldBytes ? utf8.decode(oldBytes) : "";
    const newText = newBytes ? utf8.decode(newBytes) : "";
    const html = await renderDiffHtml({ name: file.path, contents: oldText }, { name: file.path, contents: newText }, view);
    const lines = Math.max(oldText.split("\n").length, newText.split("\n").length);
    return { file, html, note: null, lines };
  });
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
  const root = isFragment ? <PageBox meta={meta}>{element}</PageBox> : <Document meta={meta}>{element}</Document>;
  const stream = await renderToReadableStream(root);
  const headers = new Headers({
    "content-type": "text/html; charset=utf-8",
    "cache-control": cacheControl,
    vary: extraHeaders.vary ? FRAGMENT_HEADER + ", " + extraHeaders.vary : FRAGMENT_HEADER,
  });
  for (const [k, v] of Object.entries(extraHeaders)) if (k.toLowerCase() !== "vary") headers.set(k, v);
  if (isFragment) {
    headers.set(FRAGMENT_HEADER, "1");
    headers.set(TITLE_HEADER, encodeURIComponent(meta.title));
  }
  return new Response(stream, { status, headers });
}

export async function handlePage(request: Request, env: UiEnv, context: ExecutionContext, inner: Inner): Promise<Response> {
  const url = new URL(request.url);
  const isFragment = request.headers.get(FRAGMENT_HEADER) === "1";
  const now = Date.now();
  const parts = url.pathname.split("/").filter(Boolean).map((segment) => {
    try {
      return decodeURIComponent(segment);
    } catch {
      return segment;
    }
  });

  try {
    if (parts.length === 0) {
      const snapshot = await hubSnapshot(env);
      const globalSeries = combineRates(snapshot.repos);
      const meta: PageMeta = {
        title: "nanoversion",
        crumbs: [],
        nav: null,
        livePath: "/api/live",
        mode: "hub",
        series: JSON.stringify(globalSeries),
      };
      return streamHtml(<HubView snapshot={snapshot} />, meta, isFragment, 200, FRESH);
    }

    const repoName = parts[0];
    if (!REPO_NAME.test(repoName)) throw new ApiError(404, "not found");
    const repo = new Repo(repoName, url.origin, inner, request.headers.get("authorization"));
    const view = parts.length === 1 ? "live" : parts[1];
    const rest = parts.slice(2);

    if (view === "live" || view === "activity") {
      const stub = env.REPOS.get(env.REPOS.idFromName(repoName));
      const [liveResp, refs] = await Promise.all([
        stub.fetch(new Request(url.origin + "/" + repoName + "/v1/ui/live")),
        repo.refs().catch(() => [] as { name: string; id: string }[]),
      ]);
      const snapshot: Snapshot = liveResp.ok
        ? ((await liveResp.json()) as Snapshot)
        : { type: "hello", repo: repoName, heads: {}, feed: [], series: { lands: [], rebased: [], conflicts: [], refused: [] }, agents: 0, now };
      const defRef = pickDefaultRef(refs)?.name ?? Object.keys(snapshot.heads)[0] ?? "main";
      const meta: PageMeta = {
        title: repoName + " · nanoversion",
        crumbs: [{ href: "/" + repoName, label: repoName }],
        nav: repoNav(repoName, "/" + repoName, defRef),
        livePath: "/api/r/" + repoName + "/live",
        mode: "repo",
        series: JSON.stringify(snapshot.series),
      };
      return streamHtml(<RepoLiveView repo={repoName} snapshot={snapshot} refs={refs} />, meta, isFragment, 200, FRESH);
    }

    if (view === "changeset") {
      const id = rest[0] ?? "";
      if (!HEX.test(id)) throw new ApiError(400, "invalid changeset id");
      const { view: diffView, explicit } = detectDiffView(request, url);
      const edge = caches.default;
      const cacheKey = new Request(
        url.origin + "/__ssr/changeset/" + repoName + "/" + id + "?view=" + diffView + "&frag=" + (isFragment ? "1" : "0") + "&v=" + ASSET_VER,
      );
      const hit = await edge.match(cacheKey);
      if (hit) {
        const headers = new Headers(hit.headers);
        headers.set("x-nv-cache", "edge");
        return new Response(hit.body, { status: hit.status, headers });
      }
      const [diff, refs] = await Promise.all([diffData(repo, id), repo.refs().catch(() => [] as { name: string; id: string }[])]);
      const defRef = pickDefaultRef(refs)?.name ?? "main";
      const diffsPromise = renderDiffFiles(repo, diff.files, diffView);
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
      const varyExtra: Record<string, string> = explicit ? {} : { vary: "sec-ch-ua-mobile, user-agent" };
      const response = await streamHtml(
        <ChangesetView repo={repoName} diff={diff} view={diffView} rendered={rendered} now={now} />,
        meta,
        isFragment,
        200,
        IMMUTABLE,
        varyExtra,
      );
      if (response.body) {
        const [clientBody, cacheBody] = response.body.tee();
        context.waitUntil(edge.put(cacheKey, new Response(cacheBody, { status: response.status, headers: response.headers })));
        return new Response(clientBody, { status: response.status, headers: response.headers });
      }
      return response;
    }

    if (view === "refs") {
      const refs = await repo.refs();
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
      return streamHtml(<RefsView repo={repoName} refs={refs} />, meta, isFragment, 200, FRESH);
    }

    if (view === "commits") {
      const resolved = await resolveRef(repo, rest);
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
      const cache = resolved.ref === null ? IMMUTABLE : FRESH;
      return streamHtml(<CommitsView repo={repoName} title={"Commits on " + resolved.rev} rev={resolved.rev} path="" log={log} now={now} />, meta, isFragment, 200, cache);
    }

    if (view === "history") {
      const resolved = await resolveRef(repo, rest);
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
      const cache = resolved.ref === null ? IMMUTABLE : FRESH;
      return streamHtml(
        <CommitsView repo={repoName} title={"History of " + (resolved.path || resolved.rev)} rev={resolved.rev} path={resolved.path} log={log} now={now} />,
        meta,
        isFragment,
        200,
        cache,
      );
    }

    if (view === "tree" || view === "blob") {
      const resolved = await resolveRef(repo, rest);
      const located = await entryData(repo, resolved.id, resolved.path);
      const navRef = resolved.ref ?? "main";
      const cache = resolved.ref === null ? IMMUTABLE : FRESH;
      if (located.kind === "dir") {
        const head = await repo.changeset(resolved.id);
        const readmeEntry = located.entries.find((e) => e.kind !== "dir" && README_NAME.test(e.name) && e.bytes <= 256 * 1024);
        let readme: { name: string; html: string; lines: number } | null = null;
        if (readmeEntry) {
          const bytes = await repo.blob(readmeEntry.hash);
          if (!isBinaryBytes(bytes)) {
            const text = utf8.decode(bytes);
            readme = { name: readmeEntry.name, html: await renderFileHtml(readmeEntry.name, text), lines: text.split("\n").length };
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
          <TreeView repo={repoName} resolved={resolved} dir={located} head={{ id: head.id, parents: head.parents, author: head.author, message: head.message, time: head.time, files: head.changes.length, paths: [] }} readme={readme} now={now} />,
          meta,
          isFragment,
          200,
          cache,
        );
      }
      const blobPromise = renderBlobContent(repo, resolved.id, resolved.path, located);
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
      return streamHtml(<BlobView repo={repoName} resolved={resolved} file={located} rendered={rendered} />, meta, isFragment, 200, cache);
    }

    if (view === "blame") {
      const resolved = await resolveRef(repo, rest);
      if (resolved.path === "") throw new ApiError(400, "blame requires a file path");
      const located = await entryData(repo, resolved.id, resolved.path);
      if (located.kind === "dir") throw new ApiError(400, "cannot blame a directory");
      const [blame, bytes] = await Promise.all([blameData(repo, resolved.id, resolved.path), repo.blob(located.hash)]);
      if (isBinaryBytes(bytes)) throw new ApiError(400, "cannot blame a binary file");
      const text = utf8.decode(bytes);
      const lines = highlightLinesHtml(resolved.path, text);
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
      const cache = resolved.ref === null ? IMMUTABLE : FRESH;
      return streamHtml(<BlameView repo={repoName} resolved={resolved} blame={blame} lines={lines} now={now} />, meta, isFragment, 200, cache);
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
