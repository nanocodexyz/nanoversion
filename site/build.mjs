import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { codeToTokens, isSupportedLanguage } from "../workers/node_modules/@pierre/highlights/dist/index.js";
import { themes } from "../workers/node_modules/nds/dist/Highlight.js";
import { DIAGRAMS, NV_MARK_SVG } from "./diagrams.mjs";

const SITE_DIR = path.dirname(fileURLToPath(import.meta.url));
const CONTENT_DIR = path.join(SITE_DIR, "content");

const NAV_ITEMS = [
  { slug: "", label: "Home", ordinal: "01" },
  { slug: "quickstart", label: "Quickstart", ordinal: "02" },
  { slug: "concepts", label: "Concepts", ordinal: "03" },
  { slug: "cli", label: "CLI", ordinal: "04" },
  { slug: "api", label: "HTTP API", topLabel: "API", ordinal: "05" },
  { slug: "stores", label: "Stores", ordinal: "06" },
  { slug: "workers", label: "Cloudflare Workers", topLabel: "Workers", ordinal: "07" },
  { slug: "architecture", label: "Architecture", topLabel: "Arch", ordinal: "08" },
  { slug: "benchmarks", label: "Benchmarks", topLabel: "Bench", ordinal: "09" },
  { slug: "contributing", label: "Contributing", topLabel: "Contrib", ordinal: "10" },
  { slug: "ds", label: "Design System", topLabel: "DS", ordinal: "11" },
];

const REPO_URL = "https://github.com/nanocodexyz/nanoversion";

function escapeHtml(text) {
  return String(text)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

function slugify(text) {
  return text
    .toLowerCase()
    .replace(/`([^`]+)`/g, "$1")
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

function parseFrontmatter(raw) {
  if (!raw.startsWith("---\n")) return { meta: {}, body: raw };
  const end = raw.indexOf("\n---\n", 4);
  if (end === -1) return { meta: {}, body: raw };
  const block = raw.slice(4, end);
  const meta = {};
  for (const line of block.split("\n")) {
    const idx = line.indexOf(":");
    if (idx === -1) continue;
    meta[line.slice(0, idx).trim()] = line.slice(idx + 1).trim();
  }
  return { meta, body: raw.slice(end + 5) };
}

function renderInline(text) {
  const tokens = [];
  let work = text.replace(/`([^`]+)`/g, (_, code) => {
    const idx = tokens.push("<code>" + escapeHtml(code) + "</code>") - 1;
    return "\u0000" + idx + "\u0000";
  });
  work = escapeHtml(work);
  work = work.replace(/\[([^\]]+)\]\(([^)]+)\)/g, (_, label, href) => {
    const external = /^https?:\/\//.test(href);
    const attrs = external ? ' target="_blank" rel="noopener noreferrer"' : "";
    return '<a href="' + href + '"' + attrs + ">" + label + "</a>";
  });
  work = work.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  work = work.replace(/(^|[^*])\*([^*]+)\*/g, "$1<em>$2</em>");
  return work.replace(/\u0000(\d+)\u0000/g, (_, idx) => tokens[Number(idx)]);
}

const LANG_ALIASES = {
  sh: "bash",
  shell: "bash",
  zsh: "bash",
  rs: "rust",
  ts: "typescript",
  js: "javascript",
  yml: "yaml",
  py: "python",
  md: "markdown",
};

function resolveHighlightLang(raw) {
  const normalized = String(raw || "").trim().toLowerCase();
  if (!normalized) return null;
  if (isSupportedLanguage(normalized)) return normalized;
  const aliased = LANG_ALIASES[normalized];
  if (aliased && isSupportedLanguage(aliased)) return aliased;
  return null;
}

function highlightCode(lang, content) {
  const resolved = resolveHighlightLang(lang);
  if (!resolved) return escapeHtml(content);
  const result = codeToTokens(content, {
    lang: resolved,
    themes: { light: themes.light, dark: themes.dark },
    defaultColor: "light",
    cssVariablePrefix: "--nv-t-",
  });
  return result.tokens
    .map((line) =>
      line
        .map((token) => {
          const text = escapeHtml(token.content);
          const style = token.htmlStyle;
          if (!style) return text;
          const css = typeof style === "string" ? style : Object.entries(style).map(([k, v]) => k + ":" + v).join(";");
          return css ? '<span style="' + escapeHtml(css) + '">' + text + "</span>" : text;
        })
        .join("")
    )
    .join("\n");
}

function renderCodeBlock(lang, title, content) {
  const label = title || lang || "text";
  return '<div class="nv-code">\n  <div class="nv-code-header">\n    <span class="nv-code-label">' + escapeHtml(label) + '</span>\n    <button class="nv-code-copy" type="button" data-nv-copy><span aria-live="polite">Copy</span></button>\n  </div>\n  <pre><code>' + highlightCode(lang, content) + '</code></pre>\n</div>';
}

function renderCliBlock(title, content) {
  const htmlLines = content.split("\n").map((line) => {
    if (line.startsWith("$ ")) {
      return '<span class="nv-cli-line"><span class="nv-cli-prompt">$ </span><span class="nv-cli-cmd">' + escapeHtml(line.slice(2)) + "</span></span>";
    }
    if (line.startsWith("# ")) {
      return '<span class="nv-cli-line nv-cli-comment">' + escapeHtml(line) + "</span>";
    }
    if (line.startsWith("err: ")) {
      return '<span class="nv-cli-line nv-cli-err">' + escapeHtml(line.slice(5)) + "</span>";
    }
    if (line.startsWith("ok: ")) {
      return '<span class="nv-cli-line nv-cli-ok">' + escapeHtml(line.slice(4)) + "</span>";
    }
    return '<span class="nv-cli-line nv-cli-out">' + escapeHtml(line) + "</span>";
  }).join("\n");
  return '<div class="nv-cli">\n  <div class="nv-cli-header">\n    <span class="nv-cli-title">' + escapeHtml(title || "terminal") + '</span>\n    <button class="nv-code-copy" type="button" data-nv-copy><span aria-live="polite">Copy</span></button>\n  </div>\n  <div class="nv-cli-body">' + htmlLines + "</div>\n</div>";
}

function renderCallout(tone, content) {
  const allowed = ["note", "tip", "important", "warning", "caution"];
  const normalized = allowed.includes(tone) ? tone : "note";
  const label = normalized[0].toUpperCase() + normalized.slice(1);
  const inner = renderMarkdown(content, { collectToc: false }).html;
  return '<aside class="nv-callout" data-tone="' + normalized + '" aria-label="' + label + '">\n  <span class="nv-callout-label">' + label + '</span>\n  <div class="nv-callout-content">' + inner + "</div>\n</aside>";
}

function renderEndpoint(content) {
  const fields = {};
  for (const line of content.split("\n")) {
    const idx = line.indexOf(":");
    if (idx === -1) continue;
    fields[line.slice(0, idx).trim().toLowerCase()] = line.slice(idx + 1).trim();
  }
  const method = (fields.method || "GET").toUpperCase();
  const methodClass = method === "POST" ? "nv-method-post" : "nv-method-get";
  const tierHtml = fields.tier ? '<span class="nv-endpoint-tier">' + escapeHtml(fields.tier) + "</span>" : "";
  const refusals = (fields.refusals || "")
    .split("|")
    .map((s) => s.trim())
    .filter(Boolean)
    .map((entry) => {
      const m = entry.match(/^(\d{3})\s+(.+)$/);
      if (m) return '<span class="nv-refusal-badge"><span class="nv-refusal-status">' + m[1] + "</span> " + escapeHtml(m[2]) + "</span>";
      return '<span class="nv-refusal-badge">' + escapeHtml(entry) + "</span>";
    })
    .join("");
  const idAttr = fields.id ? ' id="' + escapeHtml(fields.id) + '"' : "";
  return '<section class="nv-endpoint"' + idAttr + '>\n  <div class="nv-endpoint-head">\n    <span class="nv-method ' + methodClass + '">' + escapeHtml(method) + '</span>\n    <code class="nv-endpoint-path">' + escapeHtml(fields.path || "/v1/...") + "</code>\n    " + tierHtml + '\n  </div>\n  <div class="nv-endpoint-body">\n    ' + (fields.desc ? '<p class="nv-endpoint-desc">' + renderInline(fields.desc) + "</p>" : "") + '\n    <dl class="nv-endpoint-grid">\n      <dt class="nv-endpoint-k">Request</dt>\n      <dd class="nv-endpoint-v">' + renderInline(fields.request || "Empty body") + '</dd>\n      <dt class="nv-endpoint-k">Response</dt>\n      <dd class="nv-endpoint-v">' + renderInline(fields.response || "200 application/octet-stream") + "</dd>" + (refusals ? '\n      <dt class="nv-endpoint-k">Refusals</dt>\n      <dd class="nv-endpoint-v"><div class="nv-refusal-list">' + refusals + "</div></dd>" : "") + "\n    </dl>\n  </div>\n</section>";
}

function renderDiagram(name) {
  const diagram = DIAGRAMS[name.trim()];
  if (!diagram) throw new Error("Unknown diagram: " + name);
  return '<figure class="nv-diagram" data-nv-diagram data-nv-diagram-title="' + escapeHtml(diagram.title) + '">\n  <div class="nv-diagram-bar">\n    <span class="nv-diagram-title">' + escapeHtml(diagram.title) + '</span>\n    <span class="nv-diagram-title">Click to zoom</span>\n  </div>\n  <button class="nv-diagram-trigger" type="button" data-nv-zoom aria-label="Zoom ' + escapeHtml(diagram.title) + '">\n    ' + diagram.svg + '\n  </button>\n  <figcaption class="nv-diagram-caption">' + escapeHtml(diagram.caption) + "</figcaption>\n</figure>";
}

function renderTabs(content, idBase) {
  const sections = [];
  let current = null;
  for (const line of content.split("\n")) {
    const match = line.match(/^===\s+(.+)$/);
    if (match) {
      if (current) sections.push(current);
      current = { title: match[1].trim(), lines: [] };
    } else if (current) {
      current.lines.push(line);
    }
  }
  if (current) sections.push(current);
  const buttons = sections.map((sec, i) =>
    '<button class="nv-tab" role="tab" type="button" id="' + idBase + "-t" + i + '" aria-controls="' + idBase + "-p" + i + '" aria-selected="' + (i === 0 ? "true" : "false") + '" tabindex="' + (i === 0 ? "0" : "-1") + '">' + escapeHtml(sec.title) + "</button>"
  ).join("");
  const panels = sections.map((sec, i) => {
    const inner = renderMarkdown(sec.lines.join("\n").trim(), { collectToc: false }).html;
    return '<div class="nv-tabpanel" role="tabpanel" id="' + idBase + "-p" + i + '" aria-labelledby="' + idBase + "-t" + i + '"' + (i === 0 ? "" : " hidden") + ">" + inner + "</div>";
  }).join("\n");
  return '<div class="nv-tabs" data-nv-tabs>\n  <div class="nv-tablist" role="tablist" aria-label="Options">' + buttons + "</div>\n  " + panels + "\n</div>";
}

function isNumericCell(text) {
  const t = text.trim();
  if (!t || t === "—" || t === "-" || t === "n/a") return true;
  return /^[0-9][0-9,.\s]*(%|x|ms|µs|us|s|B|KiB|MiB|GiB|KB|MB|GB|\/s)?$/.test(t);
}

function renderTable(lines) {
  const parseRow = (line) => line.trim().replace(/^\|/, "").replace(/\|$/, "").split("|").map((c) => c.trim());
  const headers = parseRow(lines[0]);
  const rows = lines.slice(2).map(parseRow);
  const numericCols = headers.map((_, colIdx) => {
    const values = rows.map((r) => r[colIdx] || "").filter(Boolean);
    return values.length > 0 && values.every(isNumericCell);
  });
  const thead = headers.map((h, i) => "<th" + (numericCols[i] ? ' class="nv-num"' : "") + ">" + renderInline(h) + "</th>").join("");
  const tbody = rows.map((row) => "<tr>" + row.map((cell, i) => "<td" + (numericCols[i] ? ' class="nv-num"' : "") + ">" + renderInline(cell) + "</td>").join("") + "</tr>").join("\n");
  return '<div class="nv-table-wrap"><table class="nv-table"><thead><tr>' + thead + "</tr></thead><tbody>" + tbody + "</tbody></table></div>";
}

function renderMarkdown(md, opts = { collectToc: true }) {
  const lines = md.replace(/\r\n/g, "\n").split("\n");
  const out = [];
  const toc = [];
  const usedIds = new Map();
  let tabCounter = 0;
  let i = 0;
  function uniqueId(text) {
    const base = slugify(text) || "section";
    const count = usedIds.get(base) || 0;
    usedIds.set(base, count + 1);
    return count === 0 ? base : base + "-" + count;
  }
  while (i < lines.length) {
    const line = lines[i];
    if (line.trim() === "") { i += 1; continue; }
    if (line.trim() === "<!-- raw -->") {
      i += 1;
      const buf = [];
      while (i < lines.length && lines[i].trim() !== "<!-- /raw -->") { buf.push(lines[i]); i += 1; }
      i += 1;
      out.push(buf.join("\n"));
      continue;
    }
    const fenceMatch = line.match(/^(`{3,4})([^\s`]*)(?:\s+(.*))?$/);
    if (fenceMatch) {
      const fence = fenceMatch[1];
      const lang = fenceMatch[2] || "";
      const rest = (fenceMatch[3] || "").trim();
      i += 1;
      const buf = [];
      while (i < lines.length && lines[i].trim() !== fence) { buf.push(lines[i]); i += 1; }
      i += 1;
      const content = buf.join("\n");
      if (lang === "cli") out.push(renderCliBlock(rest.replace(/^title="|"$|^'|'$/g, ""), content));
      else if (lang === "callout") out.push(renderCallout(rest.toLowerCase(), content));
      else if (lang === "endpoint") out.push(renderEndpoint(content));
      else if (lang === "diagram") out.push(renderDiagram(rest || content));
      else if (lang === "tabs") { tabCounter += 1; out.push(renderTabs(content, "nv-tabs-" + tabCounter)); }
      else out.push(renderCodeBlock(lang, rest.replace(/^title="|"$|^'|'$/g, ""), content));
      continue;
    }
    const hMatch = line.match(/^(#{2,4})\s+(.+)$/);
    if (hMatch) {
      const level = hMatch[1].length;
      const rawText = hMatch[2].trim();
      const id = uniqueId(rawText);
      if (opts.collectToc && level === 2) toc.push({ id, label: rawText.replace(/`([^`]+)`/g, "$1") });
      out.push("<h" + level + ' id="' + id + '">' + renderInline(rawText) + "</h" + level + ">");
      i += 1;
      continue;
    }
    if (line.trim().startsWith("|") && i + 1 < lines.length && /^\|[\s|:-]+\|$/.test(lines[i + 1].trim())) {
      const tbl = [line, lines[i + 1]];
      i += 2;
      while (i < lines.length && lines[i].trim().startsWith("|")) { tbl.push(lines[i]); i += 1; }
      out.push(renderTable(tbl));
      continue;
    }
    if (/^-\s+/.test(line)) {
      const items = [];
      while (i < lines.length && /^-\s+/.test(lines[i])) { items.push("<li>" + renderInline(lines[i].replace(/^-\s+/, "")) + "</li>"); i += 1; }
      out.push("<ul>" + items.join("") + "</ul>");
      continue;
    }
    if (/^\d+\.\s+/.test(line)) {
      const items = [];
      while (i < lines.length && /^\d+\.\s+/.test(lines[i])) { items.push("<li>" + renderInline(lines[i].replace(/^\d+\.\s+/, "")) + "</li>"); i += 1; }
      out.push("<ol>" + items.join("") + "</ol>");
      continue;
    }
    const para = [];
    while (i < lines.length && lines[i].trim() !== "" && !/^(`{3,4}|#{2,4}\s|-\s|\d+\.\s|\||<!-- raw -->)/.test(lines[i])) {
      para.push(lines[i].trim());
      i += 1;
    }
    out.push("<p>" + renderInline(para.join(" ")) + "</p>");
  }
  return { html: out.join("\n"), toc };
}

function pageHref(slug) {
  return slug === "" ? "/" : "/" + slug + "/";
}

function renderPage({ meta, html, toc }) {
  const currentSlug = meta.slug || "";
  const isWide = meta.layout === "wide";
  const pageTitle = currentSlug === "" ? "nanoversion — version control for agent swarms" : meta.title + " — nanoversion";
  const description = meta.lead || "Version control for agent swarms. Rust, std only, TigerStyle.";
  const topNav = NAV_ITEMS.map((item) => {
    const cur = item.slug === currentSlug ? ' aria-current="page"' : "";
    return '<a class="nv-nav-link" href="' + pageHref(item.slug) + '"' + cur + '><span class="nv-ordinal">' + item.ordinal + " </span>" + escapeHtml(item.topLabel || item.label) + "</a>";
  }).join("\n        ");
  const sidebarNav = NAV_ITEMS.map((item) => {
    const cur = item.slug === currentSlug ? ' aria-current="page"' : "";
    return '<li><a class="nv-sidebar-link" href="' + pageHref(item.slug) + '"' + cur + '><span class="nv-ordinal">' + item.ordinal + " </span>" + escapeHtml(item.label) + "</a></li>";
  }).join("\n          ");
  const tocHtml = toc.length > 0 ? '<div class="nv-sidebar-group"><div class="nv-sidebar-heading">On this page</div><ul class="nv-sidebar-list">' + toc.map((h) => '<li><a class="nv-toc-link" href="#' + h.id + '">' + escapeHtml(h.label) + "</a></li>").join("") + "</ul></div>" : "";
  const footer = '<footer class="nv-footer"><span>nanoversion · Rust std-only · TigerStyle</span><span class="nv-footer-links"><a href="/quickstart/">Quickstart</a><a href="/api/">HTTP API</a><a href="/workers/">Workers</a><a href="/benchmarks/">Benchmarks</a><a href="/ds/">Design System</a><a href="' + REPO_URL + '" target="_blank" rel="noopener noreferrer">GitHub</a></span></footer>';
  const eyebrow = meta.eyebrow ? '<div class="nv-eyebrow">' + escapeHtml(meta.eyebrow) + "</div>" : "";
  const lead = meta.lead ? '<p class="nv-lead">' + renderInline(meta.lead) + "</p>" : "";
  const bodyShell = isWide
    ? '<div class="nv-shell-wide"><main class="nv-main-wide nv-prose">' + eyebrow + '<h1 class="nv-title-hero">' + escapeHtml(meta.title || "nanoversion") + '<span class="nv-dot">.</span></h1>' + lead + html + footer + "</main></div>"
    : '<div class="nv-shell"><aside class="nv-sidebar" aria-label="Documentation"><div class="nv-sidebar-group"><div class="nv-sidebar-heading">Documentation</div><ul class="nv-sidebar-list">' + sidebarNav + "</ul></div>" + tocHtml + '</aside><main class="nv-main nv-prose">' + eyebrow + '<h1 class="nv-title">' + escapeHtml(meta.title || "") + '<span class="nv-dot">.</span></h1>' + lead + html + footer + "</main></div>";
  return [
    "<!doctype html>",
    '<html lang="en">',
    "<head>",
    '  <meta charset="utf-8">',
    '  <meta name="viewport" content="width=device-width, initial-scale=1">',
    "  <title>" + escapeHtml(pageTitle) + "</title>",
    '  <meta name="description" content="' + escapeHtml(description) + '">',
    '  <script>try{var t=localStorage.getItem("nv-theme");if(t==="light"||t==="dark")document.documentElement.setAttribute("data-theme",t);}catch(e){}</script>',
    '  <link rel="stylesheet" href="/ds/tokens.css">',
    '  <link rel="stylesheet" href="/ds/components.css">',
    "</head>",
    "<body>",
    '  <header class="nv-header">',
    '    <div class="nv-header-left">',
    '      <a class="nv-brand" href="/">' + NV_MARK_SVG + "<span>nanoversion</span></a>",
    '      <nav class="nv-nav" aria-label="Site">',
    "        " + topNav,
    "      </nav>",
    "    </div>",
    '    <div class="nv-header-actions">',
    '      <button class="nv-theme-btn" type="button" data-nv-theme aria-label="Switch color theme"><span class="nv-theme-prefix">Theme: </span><span data-nv-theme-mode>auto</span></button>',
    "    </div>",
    "  </header>",
    "  " + bodyShell,
    '  <script src="/ds/nv.js" defer></script>',
    "</body>",
    "</html>",
  ].join("\n") + "\n";
}

const files = fs.readdirSync(CONTENT_DIR).filter((name) => name.endsWith(".md")).sort();
let built = 0;
for (const file of files) {
  const raw = fs.readFileSync(path.join(CONTENT_DIR, file), "utf8");
  const { meta, body } = parseFrontmatter(raw);
  const slug = meta.slug ?? (file === "index.md" ? "" : file.replace(/\.md$/, ""));
  meta.slug = slug;
  const { html, toc } = renderMarkdown(body, { collectToc: true });
  const pageHtml = renderPage({ meta, html, toc });
  const outDir = slug === "" ? SITE_DIR : path.join(SITE_DIR, slug);
  fs.mkdirSync(outDir, { recursive: true });
  fs.writeFileSync(path.join(outDir, "index.html"), pageHtml, "utf8");
  built += 1;
}
console.log("site/build.mjs: built " + built + " pages");
