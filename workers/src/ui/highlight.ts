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

export function mergeTokens(html: string): string {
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
      out += '<span style="' + style + '">' + text + TOKEN_CLOSE;
      copied = end;
    }
    out += html.slice(copied, open);
    copied = open;
    style = tokenStyle;
    text = tokenText;
    end = tokenEnd;
  }
  if (end < 0) return html;
  return out + '<span style="' + style + '">' + text + TOKEN_CLOSE + html.slice(end);
}

function shadowWrap(html: string): string {
  return '<diffs-container><template shadowrootmode="open">' + mergeTokens(html.replace(CORE_STYLE, CORE_LINK)) + "</template></diffs-container>";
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

export function blameLinesHtml(name: string, bytes: Uint8Array): { lines: string[]; style: string; clipped: boolean } {
  if (withinHighlightBounds(bytes)) return { ...highlightLinesHtml(name, PLAIN_DECODER.decode(bytes)), clipped: false };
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

export async function renderFileHtml(name: string, contents: string): Promise<string> {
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
  return shadowWrap(result.prerenderedHTML);
}

export async function renderDiffHtml(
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
  return shadowWrap(result.prerenderedHTML);
}

export function highlightLinesHtml(name: string, contents: string): { lines: string[]; style: string } {
  const detected = getFiletypeFromFileName(name);
  const lang = isSupportedLanguage(detected) ? detected : "text";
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
