import { build } from "esbuild";
import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { gzipSync } from "node:zlib";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const out = join(here, "build");
const ENTRY_GZIP_BYTES_MAX = 24 * 1024;

const palette = (name) => JSON.parse(readFileSync(join(here, "node_modules/@pierre/theme/themes", name + ".json"), "utf8")).colors;
const variables = (colors, border) =>
  [
    ["bg", colors["editor.background"]],
    ["fg", colors["editor.foreground"]],
    ["panel", colors["sideBar.background"]],
    ["border", border],
    ["link", colors["textLink.foreground"]],
    ["muted", colors["editorLineNumber.foreground"]],
    ["input", colors["input.background"]],
    ["hover", colors["list.hoverBackground"]],
    ["added", colors["gitDecoration.addedResourceForeground"]],
    ["modified", colors["gitDecoration.modifiedResourceForeground"]],
    ["deleted", colors["gitDecoration.deletedResourceForeground"]],
    ["yellow", colors["terminal.ansiYellow"]],
  ]
    .map(([name, value]) => "--" + name + ":" + value)
    .join(";");
const theme = ":root{" + variables(palette("pierre-light"), "#e5e5e5") + "}@media (prefers-color-scheme:dark){:root{" + variables(palette("pierre-dark"), "#262626") + "}}";

rmSync(out, { recursive: true, force: true });
mkdirSync(join(out, "assets"), { recursive: true });
const result = await build({
  entryPoints: { app: join(here, "src/main.ts") },
  bundle: true,
  splitting: true,
  format: "esm",
  minify: true,
  target: "es2022",
  outdir: join(out, "assets"),
  entryNames: "[name]-[hash]",
  chunkNames: "[name]-[hash]",
  assetNames: "[name]-[hash]",
  legalComments: "none",
  metafile: true,
  logLevel: "warning",
});
const outputs = result.metafile.outputs;
const entry = Object.keys(outputs).find((path) => outputs[path].entryPoint?.endsWith("src/main.ts"));
const closure = new Set();
const walk = (path) => {
  if (closure.has(path)) return;
  closure.add(path);
  for (const item of outputs[path].imports) if (item.kind === "import-statement") walk(item.path);
};
walk(entry);
let entryGzip = 0;
for (const path of closure) entryGzip += gzipSync(readFileSync(join(process.cwd(), path))).length;
const css = readFileSync(join(here, "src/style.css"), "utf8").replace(/\n\s*/g, "");
const script = "/assets/" + entry.split("/").pop();
const html = readFileSync(join(here, "src/index.html"), "utf8").replace("__CSS__", theme + css).replaceAll("__JS__", script);
writeFileSync(join(out, "index.html"), html);
writeFileSync(join(out, "_headers"), "/assets/*\n  Cache-Control: public, max-age=31536000, immutable\n");
const total = Object.keys(outputs).length;
console.log("ui: " + script + ", first paint JS " + entryGzip + " B gzip in " + closure.size + " files, html " + gzipSync(html).length + " B gzip, " + total + " files");
if (entryGzip > ENTRY_GZIP_BYTES_MAX) {
  console.error("ui: first paint JS " + entryGzip + " B gzip is over ENTRY_GZIP_BYTES_MAX " + ENTRY_GZIP_BYTES_MAX);
  process.exit(1);
}
