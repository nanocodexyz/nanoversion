import { build } from "esbuild";
import { copyFileSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { gzipSync } from "node:zlib";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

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

const fontCss = '@font-face{font-family:"CommitMono";font-style:normal;font-weight:200 700;font-display:swap;src:url("' + fontHref + '") format("woff2")}';
const appCss = [
  "nav[hidden],template{display:none}",
  "#view[aria-busy=true]{opacity:.72;transition:opacity 120ms ease-out}",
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
  ".nv-blame-meta{width:28ch;color:var(--z-nanocode-color-middle);border-right:1px solid var(--z-nanocode-color-rule);overflow:hidden;text-overflow:ellipsis;white-space:nowrap}",
  ".nv-blame-ln{width:6ch;text-align:right;color:var(--z-nanocode-color-middle);user-select:none;font-variant-numeric:tabular-nums}",
  ".nv-blame-code{overflow-x:auto;white-space:pre}",
  ".nv-blame tr[data-group]{border-top:1px solid var(--z-nanocode-color-rule)}",
  ".nv-blame-wrap{overflow-x:auto}",
  "@media (prefers-color-scheme:dark){.nv-blame-code span[style*=\"--nv-t-dark\"]{color:var(--nv-t-dark)!important}}",
  ".nv-head-meta{margin-left:auto;display:inline-flex;align-items:center;gap:1ch;flex-shrink:0}",
  "@media (max-width:640px){.nv-blame-meta{width:16ch}}",
].join("");

const criticalCss = fontCss + sharedCss + siteBodyCss + swarmCss + appCss;
const cssGzip = gzipSync(criticalCss).length;

writeFileSync(join(out, "_headers"), "/assets/*\n  Cache-Control: public, max-age=31536000, immutable\n");

const nextAssets = [
  "export const CLIENT_SCRIPT = " + JSON.stringify(script) + ";",
  "export const FONT_HREF = " + JSON.stringify(fontHref) + ";",
  "export const CRITICAL_CSS = " + JSON.stringify(criticalCss) + ";",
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
