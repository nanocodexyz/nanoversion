import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const SITE_DIR = path.dirname(fileURLToPath(import.meta.url));
const IGNORE_DIRS = new Set(["content", "node_modules", ".wrangler"]);

function walkHtml(dir, results = []) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (IGNORE_DIRS.has(entry.name)) continue;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) walkHtml(full, results);
    else if (entry.isFile() && entry.name.endsWith(".html")) results.push(full);
  }
  return results;
}

function collectIds(html) {
  const ids = new Set();
  for (const m of html.matchAll(/\bid="([^"]+)"/g)) ids.add(m[1]);
  return ids;
}

function resolveTarget(fromFile, rawHref) {
  const [urlPart, hashPart] = rawHref.split("#");
  let targetFile;
  if (!urlPart) targetFile = fromFile;
  else if (urlPart.startsWith("/")) {
    const candidate = path.join(SITE_DIR, urlPart.slice(1));
    targetFile = fs.existsSync(candidate) && fs.statSync(candidate).isFile() ? candidate : path.join(candidate, "index.html");
  } else {
    const candidate = path.resolve(path.dirname(fromFile), urlPart);
    targetFile = fs.existsSync(candidate) && fs.statSync(candidate).isFile() ? candidate : path.join(candidate, "index.html");
  }
  return { targetFile, hash: hashPart || null };
}

const htmlFiles = walkHtml(SITE_DIR).sort();
if (htmlFiles.length === 0) { console.error("check: no HTML files found"); process.exit(1); }
const idsByFile = new Map(htmlFiles.map((f) => [f, collectIds(fs.readFileSync(f, "utf8"))]));
const errors = [];
let checkedRefs = 0;

for (const file of htmlFiles) {
  const rel = path.relative(SITE_DIR, file);
  const html = fs.readFileSync(file, "utf8");
  for (const m of html.matchAll(/<(?:link|script)\b[^>]*?(?:href|src)="(https?:\/\/[^"]+)"/g)) {
    errors.push(rel + ": external asset forbidden: " + m[1]);
  }
  for (const m of html.matchAll(/\b(?:href|src)="([^"]+)"/g)) {
    const ref = m[1];
    if (/^(?:https?:|mailto:|data:)/.test(ref)) continue;
    checkedRefs += 1;
    const { targetFile, hash } = resolveTarget(file, ref);
    if (!fs.existsSync(targetFile)) {
      errors.push(rel + ': broken link/asset "' + ref + '" -> missing ' + path.relative(SITE_DIR, targetFile));
      continue;
    }
    if (hash && targetFile.endsWith(".html")) {
      const ids = idsByFile.get(targetFile);
      if (!ids || !ids.has(hash)) errors.push(rel + ': broken anchor "' + ref + '" -> #' + hash + " not in " + path.relative(SITE_DIR, targetFile));
    }
  }
}

if (errors.length > 0) {
  for (const err of errors) console.error("ERROR:", err);
  console.error("check: FAIL (" + errors.length + " errors)");
  process.exit(1);
}
console.log("check: PASS (" + htmlFiles.length + " pages, " + checkedRefs + " internal links & assets verified)");
