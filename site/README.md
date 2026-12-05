# nanoversion docs & design system

Static documentation site and design system for `nanoversion`, derived from the nanocode design system (`nds`) with local Commit Mono, warm paper and near-black surfaces, hairline rules, zero runtime dependencies, and no external CDNs.

## Layout

- `ds/` — design tokens (`tokens.css`), plain HTML/CSS components (`components.css`), minimal vanilla JS (`nv.js`), local Commit Mono variable font (`fonts/`), and the token/component showcase (`ds/index.html`).
- `content/` — Markdown sources for all pages.
- `diagrams.mjs` — inline SVG mark and architecture diagrams.
- `build.mjs` — zero-dependency Node builder (`node site/build.mjs`).
- `check.mjs` — internal link, anchor, and offline-asset checker (`node site/check.mjs`).
- `wrangler.toml` + `.assetsignore` — Cloudflare Workers Static Assets config.

## Build & verify

```sh
node site/build.mjs
node site/check.mjs
```

## Serve locally

With Cloudflare Wrangler (default port `8787`):

```sh
cd site && npx wrangler dev
```

With Python (zero npm installs, port `4173`):

```sh
python3 -m http.server 4173 --directory site
```

## Deploy

```sh
cd site && npx wrangler deploy
```
