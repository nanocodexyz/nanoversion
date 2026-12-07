import { type DiffsThemeNames, getFiletypeFromFileName, registerCustomTheme } from "@pierre/diffs";
import { preloadFile, preloadMultiFileDiff } from "@pierre/diffs/ssr";
import { codeToTokens, isSupportedLanguage } from "@pierre/highlights";
import { themes } from "nds/highlight";
import { DIFFS_CSS_HREF } from "./assets";

const LIGHT_THEME = "nanocode-light";
const DARK_THEME = "nanocode-dark";
const CORE_STYLE = /<style data-core-css="">[\s\S]*?<\/style>/;
const CORE_LINK = '<link rel="stylesheet" href="' + DIFFS_CSS_HREF + '">';
const SHADOW_CSS = [
  ':host{--diffs-font-family:"CommitMono",monospace;--diffs-font-size:13px;--diffs-line-height:1.45;--diffs-bg:transparent;--diffs-gap-block:0;--diffs-gap-inline:0}',
  "pre{margin:0}",
].join("");

let registered = false;

const CACHE_BYTES_MAX = 16 * 1024 * 1024;
const CACHE_ENTRY_OVERHEAD = 96;
const rendered = new Map<string, { value: unknown; size: number }>();
let renderedBytes = 0;

function recallRendered<T>(key: string): T | undefined {
  const entry = rendered.get(key);
  if (entry === undefined) return undefined;
  rendered.delete(key);
  rendered.set(key, entry);
  return entry.value as T;
}

function rememberRendered<T>(key: string, value: T, chars: number): T {
  const size = (chars + key.length) * 2 + CACHE_ENTRY_OVERHEAD;
  const old = rendered.get(key);
  if (old !== undefined) {
    renderedBytes -= old.size;
    rendered.delete(key);
  }
  if (size > CACHE_BYTES_MAX / 4) return value;
  while (renderedBytes + size > CACHE_BYTES_MAX) {
    const oldest = rendered.entries().next().value as [string, { value: unknown; size: number }];
    rendered.delete(oldest[0]);
    renderedBytes -= oldest[1].size;
  }
  rendered.set(key, { value, size });
  renderedBytes += size;
  return value;
}

function languageOf(name: string): string {
  const detected = getFiletypeFromFileName(name);
  return isSupportedLanguage(detected) ? detected : "text";
}

function countLines(text: string): number {
  let lines = 1;
  for (let at = text.indexOf("\n"); at >= 0; at = text.indexOf("\n", at + 1)) lines++;
  return lines;
}

export function highlightCacheStats(): { entries: number; bytes: number } {
  return { entries: rendered.size, bytes: renderedBytes };
}

export function clearHighlightCache(): void {
  rendered.clear();
  renderedBytes = 0;
}

export interface EdgeHandle {
  origin: string;
  waitUntil(promise: Promise<unknown>): void;
}

const EDGE_SCHEMA = "1";
const EDGE_CACHE_CONTROL = "public, max-age=31536000, immutable";
const EDGE_LINES_HEADER = "x-nv-lines";
const EDGE_CHANGED_HEADER = "x-nv-changed";
let edgeVersion = "";

function edgeVersionTag(): string {
  if (edgeVersion !== "") return edgeVersion;
  const source = EDGE_SCHEMA + DIFFS_CSS_HREF + SHADOW_CSS + DEFAULT_TOKEN_STYLE + CORE_LINK + mergeTokens.toString() + shadowWrap.toString() + compactGutter.toString() + compactDiff.toString() + highlightLinesHtml.toString();
  let hash = 0x811c9dc5;
  for (let index = 0; index < source.length; index++) hash = Math.imul(hash ^ source.charCodeAt(index), 0x01000193);
  edgeVersion = (hash >>> 0).toString(36);
  return edgeVersion;
}

function edgeKey(edge: EdgeHandle, kind: string, lang: string, id: string): string {
  return edge.origin + "/__nv_hl/" + edgeVersionTag() + "/" + kind + "/" + encodeURIComponent(lang) + "/" + id;
}

async function edgeRecall(edge: EdgeHandle, kind: string, lang: string, id: string): Promise<Response | undefined> {
  if (typeof caches === "undefined") return undefined;
  return (await caches.default.match(edgeKey(edge, kind, lang, id)).catch(() => undefined)) ?? undefined;
}

function edgeStore(edge: EdgeHandle, kind: string, lang: string, id: string, body: string, meta: Record<string, string>): void {
  if (typeof caches === "undefined") return;
  const headers = new Headers(meta);
  headers.set("cache-control", EDGE_CACHE_CONTROL);
  headers.set("content-type", "text/plain; charset=utf-8");
  edge.waitUntil(caches.default.put(edgeKey(edge, kind, lang, id), new Response(body, { headers })).catch(() => undefined));
}

function ensureThemes(): void {
  if (registered) return;
  registered = true;
  registerCustomTheme(LIGHT_THEME, async () => themes.light, "zed");
  registerCustomTheme(DARK_THEME, async () => themes.dark, "zed");
}

function themePair(): { light: DiffsThemeNames; dark: DiffsThemeNames } {
  return {
    light: LIGHT_THEME as DiffsThemeNames,
    dark: DARK_THEME as DiffsThemeNames,
  };
}

const TOKEN_OPEN = '<span style="--diffs-token-dark:';
const TOKEN_STYLE_END = '">';
const TOKEN_CLOSE = "</span>";

const DEFAULT_TOKEN_STYLE = ("--diffs-token-dark:" + themes.dark.style["editor.foreground"] + ";--diffs-token-light:" + themes.light.style["editor.foreground"]).toLowerCase();

export function mergeTokens(html: string, classes: Map<string, string>): string {
  const emit = (style: string, text: string): string => {
    if (style === DEFAULT_TOKEN_STYLE) return text;
    let tag = classes.get(style);
    if (tag === undefined) {
      tag = "k" + classes.size.toString(36);
      classes.set(style, tag);
    }
    return '<span class="' + tag + '">' + text + TOKEN_CLOSE;
  };
  let out = "";
  let copied = 0;
  let from = 0;
  let style = "";
  let text = "";
  let end = -1;
  for (;;) {
    const open = html.indexOf(TOKEN_OPEN, from);
    if (open < 0) break;
    from = open + TOKEN_OPEN.length;
    const styleStart = open + 13;
    const styleEnd = html.indexOf(TOKEN_STYLE_END, from);
    if (styleEnd < 0) break;
    const textStart = styleEnd + TOKEN_STYLE_END.length;
    const textEnd = html.indexOf("<", textStart);
    if (textEnd < 0 || !html.startsWith(TOKEN_CLOSE, textEnd)) continue;
    const tokenStyle = html.slice(styleStart, styleEnd);
    const tokenText = html.slice(textStart, textEnd);
    const tokenEnd = textEnd + TOKEN_CLOSE.length;
    from = tokenEnd;
    if (end === open && tokenStyle === style) {
      text += tokenText;
      end = tokenEnd;
      continue;
    }
    if (end >= 0) {
      out += emit(style, text);
      copied = end;
    }
    out += html.slice(copied, open);
    copied = open;
    style = tokenStyle;
    text = tokenText;
    end = tokenEnd;
  }
  if (end < 0) return html;
  return out + emit(style, text) + html.slice(end);
}

function shadowWrap(html: string): string {
  const classes = new Map<string, string>();
  const body = mergeTokens(html.replace(CORE_STYLE, CORE_LINK), classes);
  let rules = "";
  for (const [style, tag] of classes) rules += "." + tag + "{" + style + "}";
  const at = body.indexOf(CORE_LINK);
  const head = at < 0 ? 0 : at + CORE_LINK.length;
  const sheet = rules === "" ? "" : "<style>" + rules + "</style>";
  return '<diffs-container><template shadowrootmode="open">' + body.slice(0, head) + sheet + body.slice(head) + "</template></diffs-container>";
}

const GUTTER_OPEN = '<div data-gutter="" style="grid-row: span ';
const CONTENT_OPEN = '<div data-content="" style="grid-row: span ';
const LINE_OPEN = /<div data-line="\d+" data-line-type="context" data-line-index="\d+">/g;
const NUMBER_MARK = ' data-column-number="';

export function compactGutter(html: string): string {
  const gutter = html.indexOf(GUTTER_OPEN);
  if (gutter < 0) return html;
  const lines = Number.parseInt(html.slice(gutter + GUTTER_OPEN.length, gutter + GUTTER_OPEN.length + 8), 10);
  const content = html.indexOf(CONTENT_OPEN, gutter);
  if (!(lines >= 1) || content < 0) return html;
  let counted = 0;
  for (let at = html.indexOf(NUMBER_MARK, gutter); at >= 0 && at < content; at = html.indexOf(NUMBER_MARK, at + 1)) counted++;
  if (counted !== lines) return html;
  let numbers = "1";
  for (let line = 2; line <= lines; line++) numbers += "\n" + line;
  return (
    html.slice(0, gutter) +
    GUTTER_OPEN +
    lines +
    ';display:block"><div data-column-number=""><span data-line-number-content="">' +
    numbers +
    "</span></div></div>" +
    html.slice(content).replace(LINE_OPEN, '<div data-line="">')
  );
}

const DIFF_LINE_OPEN = /<div data-line="\d+"(?: data-alt-line="\d+")? data-line-type="(context|change-addition|change-deletion)" data-line-index="[\d,]+"(?: contenteditable="false")?>/g;
const DIFF_NUMBER = /<div data-line-type="(context|change-addition|change-deletion)" data-column-number="(\d+)" data-line-index="[\d,]+"><span data-line-number-content="">\d+<\/span><\/div>/g;
const DIFF_EMPTY_SPRITE = /<svg data-icon-sprite data-icon-sprite-partial aria-hidden="true" width="0" height="0"><\/svg>/g;
const DIFF_SEPARATOR_OPEN = /(<div data-separator="line-info" data-expand-index="\d+"(?: data-separator-first="")?) contenteditable="false">/g;

// Context and addition numbers merge into one spanning block per run, which paints identically. A deletion
// bar is a repeating hatch whose tiles restart at each line, so deletions keep one block per line.
function diffNumberRun(type: string, numbers: string, count: number): string {
  return (
    "<div" +
    (type === "context" ? "" : ' data-line-type="' + type + '"') +
    ' data-column-number=""' +
    (count > 1 ? ' style="grid-row:span ' + count + '"' : "") +
    '><span data-line-number-content="">' +
    numbers +
    "</span></div>"
  );
}

export function compactDiff(html: string): string {
  let out = "";
  let copied = 0;
  let type = "";
  let numbers = "";
  let count = 0;
  let end = -1;
  DIFF_NUMBER.lastIndex = 0;
  for (let match = DIFF_NUMBER.exec(html); match !== null; match = DIFF_NUMBER.exec(html)) {
    if (match.index === end && match[1] === type && type !== "change-deletion") {
      numbers += "\n" + match[2];
      count++;
    } else {
      if (count > 0) out += diffNumberRun(type, numbers, count);
      out += html.slice(copied, match.index);
      type = match[1];
      numbers = match[2];
      count = 1;
    }
    end = match.index + match[0].length;
    copied = end;
  }
  if (count > 0) out += diffNumberRun(type, numbers, count);
  return (out + html.slice(copied))
    .replace(DIFF_LINE_OPEN, (_, kind: string) => (kind === "context" ? '<div data-line="">' : '<div data-line="" data-line-type="' + kind + '">'))
    .replace(DIFF_SEPARATOR_OPEN, "$1>")
    .replace(DIFF_EMPTY_SPRITE, "");
}

const TEXT_ESCAPE = /[&<>]/g;

function escapeText(input: string): string {
  return input.replace(TEXT_ESCAPE, (ch) => (ch === "&" ? "&amp;" : ch === "<" ? "&lt;" : "&gt;"));
}

export function escapeHtml(input: string): string {
  return input.replace(/[&<>"]/g, (ch) => (ch === "&" ? "&amp;" : ch === "<" ? "&lt;" : ch === ">" ? "&gt;" : "&quot;"));
}

const TEXT_STYLE = ("color:" + themes.light.style["editor.foreground"] + ";--nv-t-dark:" + themes.dark.style["editor.foreground"]).toLowerCase();
const HIGHLIGHT_BYTES_MAX = 128 * 1024;
const HIGHLIGHT_LINES_MAX = 2000;
const NEWLINE = 10;
const PLAIN_PRE = '<pre style="margin:0;padding:.75rem 1rem;overflow:auto;font:13px/1.45 CommitMono,monospace">';
const PLAIN_NOTE = '<div style="padding:.5rem 1rem;font-size:.8125rem;opacity:.7">';
const PLAIN_DECODER = new TextDecoder("utf-8", { fatal: false, ignoreBOM: true });

export function withinHighlightBounds(bytes: Uint8Array): boolean {
  if (bytes.length > HIGHLIGHT_BYTES_MAX) return false;
  let lines = 1;
  for (let index = 0; index < bytes.length; index++) {
    if (bytes[index] === NEWLINE && ++lines > HIGHLIGHT_LINES_MAX) return false;
  }
  return true;
}

export function changedLineSpan(oldText: string, newText: string): number {
  if (oldText === newText) return 0;
  const a = oldText.split("\n");
  const b = newText.split("\n");
  const most = Math.min(a.length, b.length);
  let head = 0;
  while (head < most && a[head] === b[head]) head++;
  let tail = 0;
  while (tail < most - head && a[a.length - 1 - tail] === b[b.length - 1 - tail]) tail++;
  return a.length + b.length - 2 * (head + tail);
}

function clipPlainLines(bytes: Uint8Array): { text: string; shown: number } {
  const head = bytes.subarray(0, Math.min(bytes.length, HIGHLIGHT_BYTES_MAX));
  const text = PLAIN_DECODER.decode(head);
  let end = text.length;
  let shown = 1;
  for (let at = text.indexOf("\n"); at >= 0; at = text.indexOf("\n", at + 1)) {
    if (shown === HIGHLIGHT_LINES_MAX) {
      end = at;
      break;
    }
    shown++;
  }
  if (end === text.length && head.length < bytes.length && text.lastIndexOf("\n") > 0) {
    end = text.lastIndexOf("\n");
    shown = text.slice(0, end).split("\n").length;
  }
  return { text: text.slice(0, end), shown };
}

export async function recallBlameLines(name: string, blob: string, edge?: EdgeHandle): Promise<{ lines: string[]; style: string } | undefined> {
  const lang = languageOf(name);
  const key = "b\0" + blob + "\0" + lang;
  const held = recallRendered<{ lines: string[]; style: string }>(key);
  if (held !== undefined) return held;
  if (edge === undefined) return undefined;
  const hit = await edgeRecall(edge, "b", lang, blob);
  if (hit === undefined) return undefined;
  const stored = (await hit.json().catch(() => undefined)) as { lines?: string[]; style?: string } | undefined;
  if (stored === undefined || !Array.isArray(stored.lines) || typeof stored.style !== "string") return undefined;
  const value = { lines: stored.lines, style: stored.style };
  return rememberRendered(key, value, value.style.length + value.lines.reduce((sum, line) => sum + line.length, 0));
}

export function blameLinesHtml(name: string, bytes: Uint8Array, blob?: string, edge?: EdgeHandle): { lines: string[]; style: string; clipped: boolean } {
  if (withinHighlightBounds(bytes)) {
    const lang = languageOf(name);
    const key = blob === undefined ? null : "b\0" + blob + "\0" + lang;
    if (key !== null) {
      const held = recallRendered<{ lines: string[]; style: string }>(key);
      if (held !== undefined) return { ...held, clipped: false };
    }
    const fresh = highlightLinesHtml(name, PLAIN_DECODER.decode(bytes));
    if (key !== null) {
      rememberRendered(key, fresh, fresh.style.length + fresh.lines.reduce((sum, line) => sum + line.length, 0));
      if (edge !== undefined && blob !== undefined) edgeStore(edge, "b", lang, blob, JSON.stringify(fresh), {});
    }
    return { ...fresh, clipped: false };
  }
  return { lines: clipPlainLines(bytes).text.split("\n").map(escapeText), style: "", clipped: true };
}

export function plainFileHtml(bytes: Uint8Array, rawUrl: string): { html: string; lines: number } {
  const { text, shown } = clipPlainLines(bytes);
  const notice =
    PLAIN_NOTE + "Too large to highlight inline: showing the first " + shown + (shown === 1 ? " line" : " lines") + ' as plain text. <a href="' + escapeHtml(rawUrl) + '" data-instant="off">Open raw</a></div>';
  return { html: notice + PLAIN_PRE + escapeHtml(text) + "</pre>", lines: shown };
}

export function isBinaryBytes(bytes: Uint8Array): boolean {
  const limit = Math.min(bytes.length, 8000);
  for (let index = 0; index < limit; index++) if (bytes[index] === 0) return true;
  return false;
}

export interface RenderedCode {
  html: string;
  lines: number;
}

export function peekFileHtml(name: string, blob: string): RenderedCode | undefined {
  return recallRendered<RenderedCode>("f\0" + blob + "\0" + languageOf(name));
}

export async function recallFileHtml(name: string, blob: string, edge?: EdgeHandle): Promise<RenderedCode | undefined> {
  const lang = languageOf(name);
  const key = "f\0" + blob + "\0" + lang;
  const held = recallRendered<RenderedCode>(key);
  if (held !== undefined) return held;
  if (edge === undefined) return undefined;
  const hit = await edgeRecall(edge, "f", lang, blob);
  if (hit === undefined) return undefined;
  const lines = Number(hit.headers.get(EDGE_LINES_HEADER));
  const html = await hit.text().catch(() => "");
  if (html === "" || !(lines >= 1)) return undefined;
  return rememberRendered(key, { html, lines }, html.length);
}

export async function renderFileHtml(name: string, contents: string, blob?: string, edge?: EdgeHandle): Promise<string> {
  const lang = languageOf(name);
  const key = blob === undefined ? null : "f\0" + blob + "\0" + lang;
  if (key !== null) {
    const held = recallRendered<RenderedCode>(key);
    if (held !== undefined) return held.html;
  }
  const html = await renderFileUncached(name, contents);
  if (key !== null && blob !== undefined) {
    const lines = countLines(contents);
    rememberRendered(key, { html, lines }, html.length);
    if (edge !== undefined) edgeStore(edge, "f", lang, blob, html, { [EDGE_LINES_HEADER]: String(lines) });
  }
  return html;
}

async function renderFileUncached(name: string, contents: string): Promise<string> {
  ensureThemes();
  const result = await preloadFile({
    file: { name, contents },
    options: {
      theme: themePair(),
      themeType: "system",
      preferredHighlighter: "highlights",
      disableFileHeader: true,
      overflow: "scroll",
      unsafeCSS: SHADOW_CSS,
    },
  });
  return compactGutter(shadowWrap(result.prerenderedHTML));
}

export interface RenderedDiff {
  html: string;
  lines: number;
  changed: number;
}

function diffKey(name: string, oldBlob: string | null, newBlob: string | null, view: "unified" | "split"): string {
  return "d\0" + view + "\0" + (oldBlob ?? "-") + "\0" + (newBlob ?? "-") + "\0" + languageOf(name);
}

export function peekDiffHtml(name: string, oldBlob: string | null, newBlob: string | null, view: "unified" | "split"): RenderedDiff | undefined {
  return recallRendered<RenderedDiff>(diffKey(name, oldBlob, newBlob, view));
}

function diffEdgeId(oldBlob: string | null, newBlob: string | null): string {
  return (oldBlob ?? "-") + "-" + (newBlob ?? "-");
}

export async function recallDiffHtml(name: string, oldBlob: string | null, newBlob: string | null, view: "unified" | "split", edge?: EdgeHandle): Promise<RenderedDiff | undefined> {
  const key = diffKey(name, oldBlob, newBlob, view);
  const held = recallRendered<RenderedDiff>(key);
  if (held !== undefined) return held;
  if (edge === undefined) return undefined;
  const hit = await edgeRecall(edge, "d" + view, languageOf(name), diffEdgeId(oldBlob, newBlob));
  if (hit === undefined) return undefined;
  const lines = Number(hit.headers.get(EDGE_LINES_HEADER));
  const changed = Number(hit.headers.get(EDGE_CHANGED_HEADER));
  const html = await hit.text().catch(() => "");
  if (html === "" || !(lines >= 1) || !(changed >= 0)) return undefined;
  return rememberRendered(key, { html, lines, changed }, html.length);
}

export async function renderDiffHtml(
  oldFile: { name: string; contents: string },
  newFile: { name: string; contents: string },
  view: "unified" | "split",
  cache?: { oldBlob: string | null; newBlob: string | null; lines: number; changed: number },
  edge?: EdgeHandle,
): Promise<string> {
  const html = await renderDiffUncached(oldFile, newFile, view);
  if (cache !== undefined) {
    rememberRendered(diffKey(newFile.name, cache.oldBlob, cache.newBlob, view), { html, lines: cache.lines, changed: cache.changed }, html.length);
    if (edge !== undefined) {
      edgeStore(edge, "d" + view, languageOf(newFile.name), diffEdgeId(cache.oldBlob, cache.newBlob), html, { [EDGE_LINES_HEADER]: String(cache.lines), [EDGE_CHANGED_HEADER]: String(cache.changed) });
    }
  }
  return html;
}

async function renderDiffUncached(
  oldFile: { name: string; contents: string },
  newFile: { name: string; contents: string },
  view: "unified" | "split",
): Promise<string> {
  ensureThemes();
  const result = await preloadMultiFileDiff({
    oldFile,
    newFile,
    options: {
      theme: themePair(),
      themeType: "system",
      preferredHighlighter: "highlights",
      diffStyle: view,
      disableFileHeader: true,
      overflow: "scroll",
      unsafeCSS: SHADOW_CSS,
    },
  });
  return compactDiff(shadowWrap(result.prerenderedHTML));
}

export function highlightLinesHtml(name: string, contents: string): { lines: string[]; style: string } {
  const lang = languageOf(name);
  const result = codeToTokens(contents, {
    lang,
    themes: { light: themes.light, dark: themes.dark },
    defaultColor: "light",
    cssVariablePrefix: "--nv-t-",
  });
  const classes = new Map<string, string>();
  let style = "";
  const open = (css: string): string => {
    let tag = classes.get(css);
    if (tag === undefined) {
      const className = "k" + classes.size.toString(36);
      tag = '<span class="' + className + '">';
      classes.set(css, tag);
      style += "." + className + "{" + css + "}";
    }
    return tag;
  };
  const lines = result.tokens.map((line) => {
    let html = "";
    let run = "";
    let runCss = "";
    for (const token of line) {
      const tokenStyle = token.htmlStyle;
      const styled = !tokenStyle ? "" : typeof tokenStyle === "string" ? tokenStyle : Object.entries(tokenStyle).map(([k, v]) => k + ":" + v).join(";");
      const css = styled.toLowerCase() === TEXT_STYLE ? "" : styled;
      if (css !== runCss) {
        html += runCss ? open(runCss) + escapeText(run) + "</span>" : escapeText(run);
        run = "";
        runCss = css;
      }
      run += token.content;
    }
    return html + (runCss ? open(runCss) + escapeText(run) + "</span>" : escapeText(run));
  });
  return { lines, style };
}
