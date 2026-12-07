import { build } from "esbuild";
import { copyFileSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createHash } from "node:crypto";
import { gzipSync } from "node:zlib";
import { dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const out = join(here, "build");
const nds = join(here, "node_modules/nds/dist");
const generated = join(here, "../src/ui/assets.ts");
const ENTRY_GZIP_BYTES_MAX = 15 * 1024;
const FONT_NAME = "CommitMono-VF.woff2";

rmSync(out, { recursive: true, force: true });
mkdirSync(join(out, "assets"), { recursive: true });

copyFileSync(join(nds, "fonts", FONT_NAME), join(out, "assets", FONT_NAME));

const result = await build({
  entryPoints: { app: join(here, "src/main.ts") },
  bundle: true,
  format: "esm",
  minify: true,
  target: "es2022",
  outdir: join(out, "assets"),
  entryNames: "[name]-[hash]",
  legalComments: "none",
  metafile: true,
  logLevel: "warning",
});

const outputs = result.metafile.outputs;
const entry = Object.keys(outputs).find((path) => outputs[path].entryPoint?.endsWith("src/main.ts"));
const entryBytes = readFileSync(join(process.cwd(), entry));
const entryGzip = gzipSync(entryBytes).length;
const script = "/assets/" + entry.split("/").pop();
const fontHref = "/assets/" + FONT_NAME;

const sharedCss = readFileSync(join(nds, "zyzz.shared.css"), "utf8");
const siteFull = readFileSync(join(nds, "Site.styles.js.css"), "utf8");
const cut = siteFull.indexOf(".z_nanocode-ZT5C551a{");
const siteBodyCss = cut > 0 ? siteFull.slice(0, cut) : siteFull;
const swarmRaw = readFileSync(join(nds, "Swarm.js.css"), "utf8");
const swarmCss = swarmRaw.replace(/^\.z-theme-nanocode-base\{[^}]*\}\.z_scheme-dark\{[^}]*\}\.z_scheme-light\{[^}]*\}\.z_scheme-light-dark\{[^}]*\}/, "");

const diffsModule = await import(pathToFileURL(join(here, "../node_modules/@pierre/diffs/dist/style.js")).href);
const diffsCss = "@layer base, theme, rendered, unsafe;\n" + diffsModule.default;
const diffsHref = "/assets/diffs-" + createHash("sha256").update(diffsCss).digest("hex").slice(0, 10) + ".css";
writeFileSync(join(out, diffsHref), diffsCss);

const fontCss = '@font-face{font-family:"CommitMono";font-style:normal;font-weight:200 700;font-display:swap;src:url("' + fontHref + '") format("woff2")}';
const appCss = [
  "template{display:none}",
  "#app[aria-busy=true]>main{opacity:.72;transition:opacity 120ms ease-out}",
  ".nv-pill{display:inline-flex;align-items:center;gap:.5ch;padding:.15rem 1ch;border:1px solid var(--z-nanocode-color-rule);text-decoration:none;white-space:nowrap}",
  ".nv-pill:hover{background:var(--z-nanocode-color-accent);color:var(--z-nanocode-color-onAccent);border-color:var(--z-nanocode-color-accent)}",
  ".nv-pill[data-current=true]{background:var(--z-nanocode-color-text);color:var(--z-nanocode-color-bg);border-color:var(--z-nanocode-color-text)}",
  ".nv-muted{color:var(--z-nanocode-color-middle)}",
  ".nv-mono{font-variant-numeric:tabular-nums}",
  ".nv-row-link{display:flex;align-items:baseline;justify-content:space-between;gap:1ch;width:100%;text-decoration:none;min-width:0}",
  ".nv-row-link:hover{color:var(--z-nanocode-color-accent)}",
  ".nv-name{overflow:hidden;text-overflow:ellipsis;white-space:nowrap;min-width:0}",
  ".nv-msg{white-space:pre-wrap;overflow-wrap:anywhere;padding:.75rem 1ch;border:1px solid var(--z-nanocode-color-rule);background:var(--z-nanocode-color-surface)}",
  ".nv-img{display:block;max-width:100%;height:auto;padding:1rem;margin:0 auto}",
  ".nv-code{overflow-x:auto;padding:.75rem 1ch;margin:0;white-space:pre}",
  ".nv-blame{width:100%;border-collapse:collapse;table-layout:fixed}",
  ".nv-blame td{padding:0 1ch;vertical-align:top;line-height:1.45;white-space:pre}",
  ".nv-blame td:first-child{width:28ch;color:var(--z-nanocode-color-middle);border-right:1px solid var(--z-nanocode-color-rule);overflow:hidden;text-overflow:ellipsis;white-space:nowrap}",
  ".nv-blame td:nth-child(2){width:6ch;text-align:right;color:var(--z-nanocode-color-middle);user-select:none;font-variant-numeric:tabular-nums}",
  ".nv-blame td:last-child{overflow-x:auto;white-space:pre}",
  ".nv-blame tr[data-group]{border-top:1px solid var(--z-nanocode-color-rule)}",
  ".nv-blame-wrap{overflow-x:auto}",
  "@media (prefers-color-scheme:dark){.nv-blame td:last-child span{color:var(--nv-t-dark)}}",
  ".nv-head-meta{margin-left:auto;display:inline-flex;align-items:center;gap:1ch;flex-shrink:0}",
  "@media (max-width:640px){.nv-blame td:first-child{width:16ch}}",
  ".nv-heat{display:flex;flex-wrap:wrap;gap:2px;padding:.5rem 1ch;border:1px solid var(--z-nanocode-color-rule)}",
  ".nv-heat>i{flex:1 1 0;min-width:.5rem;height:1rem;background:var(--z-nanocode-color-accent);opacity:.08;transition:opacity .25s ease-out}",
].join("");

const sourceCss = fontCss + sharedCss + siteBodyCss + swarmCss + appCss;
const themeBody = /\.z-theme-nanocode-base\{([^}]*)\}/.exec(sourceCss)?.[1] ?? "";
const definedVars = new Set([...themeBody.matchAll(/(--z-nanocode-[\w-]+):/g)].map((match) => match[1]));

function stripFallbacks(css) {
  let out = "";
  let at = 0;
  for (;;) {
    const start = css.indexOf("var(--z-nanocode-", at);
    if (start < 0) return out + css.slice(at);
    let end = start + 4;
    while (/[\w-]/.test(css[end])) end++;
    if (css[end] !== "," || !definedVars.has(css.slice(start + 4, end))) {
      out += css.slice(at, end);
      at = end;
      continue;
    }
    let depth = 1;
    let next = end + 1;
    for (; next < css.length && depth > 0; next++) {
      if (css[next] === "(") depth++;
      else if (css[next] === ")") depth--;
    }
    out += css.slice(at, end) + ")";
    at = next;
  }
}

function topLevel(css) {
  const items = [];
  let depth = 0;
  let start = 0;
  let quote = "";
  for (let at = 0; at < css.length; at++) {
    const char = css[at];
    if (quote !== "") {
      if (char === quote) quote = "";
      continue;
    }
    if (char === '"' || char === "'") quote = char;
    else if (char === "{") depth++;
    else if (char === "}" && --depth === 0) {
      items.push(css.slice(start, at + 1));
      start = at + 1;
    }
  }
  return items;
}

const CLASS_TOKEN = /\.(-?[_a-zA-Z][\w-]*)/g;
const ZYZZ_TOKEN = /^z[_-]/;
const items = topLevel(stripFallbacks(sourceCss));
const classMap = new Map();
const classesOf = (item) => [...new Set([...item.replace(/"[^"]*"|'[^']*'/g, '""').matchAll(CLASS_TOKEN)].map((match) => match[1]))];
for (const item of items) {
  for (const token of classesOf(item)) if (ZYZZ_TOKEN.test(token) && !classMap.has(token)) classMap.set(token, "z" + classMap.size.toString(36));
}
const rename = (item) => item.replace(/\.(z[_-][\w-]*)/g, (whole, token) => (classMap.has(token) ? "." + classMap.get(token) : whole));
const VAR_PREFIX = "--z-nanocode-";
const VAR_SHORT = "--";
let cssBase = "";
const cssRules = [];
const keyframes = [];
for (const item of items) {
  const classes = classesOf(item);
  if (item.startsWith("@keyframes")) keyframes.push(item);
  else if (item.startsWith("@font-face") || classes.length === 0) cssBase += item;
  else cssRules.push([classes.map((token) => classMap.get(token) ?? token).join(" "), rename(item)]);
}
for (const frames of keyframes) {
  const name = /^@keyframes ([\w-]+)/.exec(frames)[1];
  const users = cssRules.filter((rule) => rule[1].includes(name) && !rule[1].startsWith("@keyframes"));
  if (users.length > 0) cssRules.push([[...new Set(users.flatMap((rule) => rule[0].split(" ")))].join(" "), frames]);
}

function splitDeclarations(body) {
  const out = [];
  let depth = 0;
  let quote = "";
  let start = 0;
  for (let at = 0; at < body.length; at++) {
    const char = body[at];
    if (quote !== "") {
      if (char === quote) quote = "";
    } else if (char === '"' || char === "'") quote = char;
    else if (char === "(") depth++;
    else if (char === ")") depth--;
    else if (char === ";" && depth === 0) {
      out.push(body.slice(start, at));
      start = at + 1;
    }
  }
  if (start < body.length) out.push(body.slice(start));
  return out;
}

const referencedVars = new Set();
for (const text of [cssBase, ...cssRules.map((rule) => rule[1])]) {
  for (const match of text.matchAll(/var\((--z-nanocode-[\w-]+)/g)) referencedVars.add(match[1]);
}
for (const rule of cssRules) {
  const text = rule[1];
  const open = text.indexOf("{");
  if (text[0] !== "." || open < 0 || text.includes("{", open + 1) || !text.includes(VAR_PREFIX)) continue;
  const kept = splitDeclarations(text.slice(open + 1, -1)).filter((declaration) => {
    const name = /^(--z-nanocode-[\w-]+):/.exec(declaration)?.[1];
    return name === undefined || referencedVars.has(name);
  });
  rule[1] = text.slice(0, open + 1) + kept.join(";") + "}";
}
function squeezeCommas(css) {
  let out = "";
  let quote = "";
  for (let at = 0; at < css.length; at++) {
    const char = css[at];
    if (quote !== "") {
      if (char === quote) quote = "";
    } else if (char === '"' || char === "'") quote = char;
    else if (char === "," && css[at + 1] === " ") {
      out += ",";
      at++;
      continue;
    }
    out += char;
  }
  return out;
}

const varCounts = new Map();
for (const text of [cssBase, ...cssRules.map((rule) => rule[1])]) {
  for (const match of text.matchAll(/--z-nanocode-[\w-]+/g)) varCounts.set(match[0], (varCounts.get(match[0]) ?? 0) + 1);
}
const varNames = new Map([...varCounts].sort((left, right) => right[1] - left[1] || (left[0] < right[0] ? -1 : 1)).map(([name], index) => [name, VAR_SHORT + index.toString(36)]));
const shorten = (text) => squeezeCommas(text.replace(/--z-nanocode-[\w-]+/g, (name) => varNames.get(name)));
cssBase = shorten(cssBase);
for (const rule of cssRules) rule[1] = shorten(rule[1]);
const criticalCss = cssBase + cssRules.map((rule) => rule[1]).join("");
const cssGzip = gzipSync(criticalCss).length;
const assetVer = createHash("sha256").update(script).update(criticalCss).update(diffsHref).update(JSON.stringify([...classMap])).digest("hex").slice(0, 12);

writeFileSync(join(out, "_headers"), "/assets/*\n  Cache-Control: public, max-age=31536000, immutable\n");

const nextAssets = [
  "export const CLIENT_SCRIPT = " + JSON.stringify(script) + ";",
  "export const FONT_HREF = " + JSON.stringify(fontHref) + ";",
  "export const DIFFS_CSS_HREF = " + JSON.stringify(diffsHref) + ";",
  "export const ASSET_VER = " + JSON.stringify(assetVer) + ";",
  "export const CSS_BASE = " + JSON.stringify(cssBase) + ";",
  "export const CSS_CLASSES: Readonly<Record<string, string>> = " + JSON.stringify(Object.fromEntries(classMap)) + ";",
  "export const CSS_RULES: readonly (readonly [string, string])[] = " + JSON.stringify(cssRules) + ";",
  "",
].join("\n");

let prevAssets = "";
try {
  prevAssets = readFileSync(generated, "utf8");
} catch {}
if (prevAssets !== nextAssets) writeFileSync(generated, nextAssets);

console.log(
  "ui: " +
    script +
    " " +
    entryBytes.length +
    " B raw / " +
    entryGzip +
    " B gzip, critical CSS " +
    Buffer.byteLength(criticalCss) +
    " B raw / " +
    cssGzip +
    " B gzip",
);

if (entryGzip > ENTRY_GZIP_BYTES_MAX) {
  console.error("ui: client JS " + entryGzip + " B gzip exceeds ENTRY_GZIP_BYTES_MAX " + ENTRY_GZIP_BYTES_MAX);
  process.exit(1);
}
