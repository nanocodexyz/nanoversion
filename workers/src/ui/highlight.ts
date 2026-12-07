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

function shadowWrap(html: string): string {
  return '<diffs-container><template shadowrootmode="open">' + html.replace(CORE_STYLE, CORE_LINK) + "</template></diffs-container>";
}

function escapeHtml(input: string): string {
  return input.replace(/[&<>"]/g, (ch) => (ch === "&" ? "&amp;" : ch === "<" ? "&lt;" : ch === ">" ? "&gt;" : "&quot;"));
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

export function highlightLinesHtml(name: string, contents: string): string[] {
  const detected = getFiletypeFromFileName(name);
  const lang = isSupportedLanguage(detected) ? detected : "text";
  const result = codeToTokens(contents, {
    lang,
    themes: { light: themes.light, dark: themes.dark },
    defaultColor: "light",
    cssVariablePrefix: "--nv-t-",
  });
  return result.tokens.map((line) =>
    line
      .map((token) => {
        const text = escapeHtml(token.content);
        const style = token.htmlStyle;
        if (!style) return text;
        const css = typeof style === "string" ? style : Object.entries(style).map(([k, v]) => k + ":" + v).join(";");
        return css ? '<span style="' + escapeHtml(css) + '">' + text + "</span>" : text;
      })
      .join(""),
  );
}
