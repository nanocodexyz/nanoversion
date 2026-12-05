---
title: Design System
eyebrow: 11 · System · site/ds/
lead: Plain HTML/CSS tokens and components derived from the nanocode design system (nds), with nanoversion's own emerald accent, inline SVG mark, and version-control visual language. Zero frameworks, zero runtime npm dependencies, zero external CDNs.
slug: ds
---

## Identity & mark

nanoversion shares the **nanocode** family architecture—local variable **Commit Mono** (`ss01`, `ss03`, `ss04`, `ss05`), warm paper (`#f1efe8`) and near-black (`#0c0c0d`) canvases, hairline `1px` rules, `ch`-unit layout grid, numbered top navigation, inverted active states, and `50ms` focus flicker—while establishing its own identity through a **signal emerald** accent (`#0b7a4b` light / `#2ee59d` dark) and a geometric changeset-landing mark.

<!-- raw -->
<div class="nv-theme-compare">
  <div class="nv-theme-pane" data-preview="light">
    <div class="nv-eyebrow">Light · warm paper (#f1efe8)</div>
    <div style="display:flex;align-items:center;gap:2ch;margin-bottom:1rem;">
      <svg style="width:40px;height:40px;display:block;" viewBox="0 0 24 24" fill="none" aria-label="nanoversion mark light">
        <rect x="4" y="17" width="4" height="4" fill="currentColor"/>
        <rect x="4" y="10" width="4" height="4" fill="currentColor"/>
        <rect x="4" y="3" width="4" height="4" fill="var(--nv-accent)"/>
        <line x1="6" y1="7" x2="6" y2="17" stroke="currentColor" stroke-width="2"/>
        <path d="M18 19V14L8 12" stroke="var(--nv-accent)" stroke-width="2" stroke-linecap="square"/>
        <path d="M18 11V7L8 5" stroke="var(--nv-accent)" stroke-width="2" stroke-linecap="square"/>
        <rect x="16" y="17" width="4" height="4" fill="currentColor"/>
        <rect x="16" y="9" width="4" height="4" fill="currentColor"/>
      </svg>
      <div>
        <div style="font-size:1.25rem;font-variation-settings:'wght' 700;">nanoversion<span class="nv-dot">.</span></div>
        <div style="color:var(--nv-middle);font-size:0.75rem;">Accent #0b7a4b · Ref #d44d0a · Tier #0a7c8c</div>
      </div>
    </div>
    <div style="display:flex;flex-wrap:wrap;gap:1ch;">
      <span class="nv-cs-glyph"><span class="nv-cs-hex">9f4c8b1e</span><span class="nv-cs-delta-put">+3</span><span class="nv-cs-delta-del">-1</span></span>
      <span class="nv-ref-badge">ref: main</span>
      <span class="nv-tier-badge">tier: daemon</span>
    </div>
  </div>
  <div class="nv-theme-pane" data-preview="dark">
    <div class="nv-eyebrow">Dark · near black (#0c0c0d)</div>
    <div style="display:flex;align-items:center;gap:2ch;margin-bottom:1rem;">
      <svg style="width:40px;height:40px;display:block;" viewBox="0 0 24 24" fill="none" aria-label="nanoversion mark dark">
        <rect x="4" y="17" width="4" height="4" fill="currentColor"/>
        <rect x="4" y="10" width="4" height="4" fill="currentColor"/>
        <rect x="4" y="3" width="4" height="4" fill="var(--nv-accent)"/>
        <line x1="6" y1="7" x2="6" y2="17" stroke="currentColor" stroke-width="2"/>
        <path d="M18 19V14L8 12" stroke="var(--nv-accent)" stroke-width="2" stroke-linecap="square"/>
        <path d="M18 11V7L8 5" stroke="var(--nv-accent)" stroke-width="2" stroke-linecap="square"/>
        <rect x="16" y="17" width="4" height="4" fill="currentColor"/>
        <rect x="16" y="9" width="4" height="4" fill="currentColor"/>
      </svg>
      <div>
        <div style="font-size:1.25rem;font-variation-settings:'wght' 700;">nanoversion<span class="nv-dot">.</span></div>
        <div style="color:var(--nv-middle);font-size:0.75rem;">Accent #2ee59d · Ref #ff6b2b · Tier #3fd7e8</div>
      </div>
    </div>
    <div style="display:flex;flex-wrap:wrap;gap:1ch;">
      <span class="nv-cs-glyph"><span class="nv-cs-hex">9f4c8b1e</span><span class="nv-cs-delta-put">+3</span><span class="nv-cs-delta-del">-1</span></span>
      <span class="nv-ref-badge">ref: main</span>
      <span class="nv-tier-badge">tier: daemon</span>
    </div>
  </div>
</div>
<!-- /raw -->

## Color tokens

Defined in `site/ds/tokens.css` with CSS `light-dark()` and `color-mix()`. Toggle the theme button in the header to test live switching across the page.

<!-- raw -->
<div class="nv-swatches">
  <div class="nv-swatch"><div class="nv-swatch-chip" style="background:var(--nv-bg)"></div><div class="nv-swatch-meta"><div class="nv-swatch-name">--nv-bg</div><div class="nv-swatch-val">#f1efe8 / #0c0c0d</div></div></div>
  <div class="nv-swatch"><div class="nv-swatch-chip" style="background:var(--nv-surface)"></div><div class="nv-swatch-meta"><div class="nv-swatch-name">--nv-surface</div><div class="nv-swatch-val">#e7e4db / #151517</div></div></div>
  <div class="nv-swatch"><div class="nv-swatch-chip" style="background:var(--nv-rule)"></div><div class="nv-swatch-meta"><div class="nv-swatch-name">--nv-rule</div><div class="nv-swatch-val">#cdc9bd / #2b2a2e</div></div></div>
  <div class="nv-swatch"><div class="nv-swatch-chip" style="background:var(--nv-middle)"></div><div class="nv-swatch-meta"><div class="nv-swatch-name">--nv-middle</div><div class="nv-swatch-val">#6f6c64 / #8b8882</div></div></div>
  <div class="nv-swatch"><div class="nv-swatch-chip" style="background:var(--nv-text)"></div><div class="nv-swatch-meta"><div class="nv-swatch-name">--nv-text</div><div class="nv-swatch-val">#141414 / #e8e6e1</div></div></div>
  <div class="nv-swatch"><div class="nv-swatch-chip" style="background:var(--nv-accent)"></div><div class="nv-swatch-meta"><div class="nv-swatch-name">--nv-accent (land/put)</div><div class="nv-swatch-val">#0b7a4b / #2ee59d</div></div></div>
  <div class="nv-swatch"><div class="nv-swatch-chip" style="background:var(--nv-ref)"></div><div class="nv-swatch-meta"><div class="nv-swatch-name">--nv-ref (refs/CAS)</div><div class="nv-swatch-val">#d44d0a / #ff6b2b</div></div></div>
  <div class="nv-swatch"><div class="nv-swatch-chip" style="background:var(--nv-tier)"></div><div class="nv-swatch-meta"><div class="nv-swatch-name">--nv-tier (tiers/derived)</div><div class="nv-swatch-val">#0a7c8c / #3fd7e8</div></div></div>
  <div class="nv-swatch"><div class="nv-swatch-chip" style="background:var(--nv-warn)"></div><div class="nv-swatch-meta"><div class="nv-swatch-name">--nv-warn (retry/stale)</div><div class="nv-swatch-val">#9a5f00 / #f0b429</div></div></div>
  <div class="nv-swatch"><div class="nv-swatch-chip" style="background:var(--nv-danger)"></div><div class="nv-swatch-meta"><div class="nv-swatch-name">--nv-danger (conflict/del)</div><div class="nv-swatch-val">#bf2626 / #f25f5c</div></div></div>
</div>
<!-- /raw -->

## Typography, spacing, radii & motion

All copy and code use bundled **Commit Mono** (`site/ds/fonts/CommitMono-VF.woff2`, OFL 1.1) with stylistic sets `ss01`, `ss03`, `ss04`, and `ss05`.

| Token | Value | Role |
| --- | --- | --- |
| `--nv-text-hero` / `--nv-leading-hero` | `2rem` / `2.5rem` | Home display title |
| `--nv-text-title` / `--nv-leading-title` | `1.5rem` / `2rem` | Page H1 title (exact `nds` title) |
| `--nv-text-sub` / `--nv-leading-sub` | `0.9375rem` / `1.375rem` | Page lead paragraph |
| `--nv-text-body` / `--nv-leading-body` | `0.8125rem` / `1.25rem` | Long-form documentation prose |
| `--nv-text-ui` / `--nv-leading-ui` | `0.8125rem` / `1.0625rem` | Nav, tables, code, CLI transcripts (exact `nds` 13px/17px) |
| `--nv-text-xs` / `--nv-leading-xs` | `0.75rem` / `1rem` | Labels, eyebrows, badges, captions |
| `--nv-radius-none` / `-xs` / `-pill` | `0px` / `2px` / `999px` | Hairline sharp surfaces by default; `2px` on `kbd` |
| `--nv-dur-flicker` / `-fast` / `-base` | `50ms` / `120ms` / `180ms` | Focus flicker & transitions; disabled under `prefers-reduced-motion` |

<!-- raw -->
<div class="nv-space-bars">
  <div class="nv-space-row"><span>--nv-space-xs</span><span>0.25rem</span><div class="nv-space-bar" style="width:0.25rem"></div></div>
  <div class="nv-space-row"><span>--nv-space-sm</span><span>0.5rem</span><div class="nv-space-bar" style="width:0.5rem"></div></div>
  <div class="nv-space-row"><span>--nv-space-md</span><span>1rem</span><div class="nv-space-bar" style="width:1rem"></div></div>
  <div class="nv-space-row"><span>--nv-space-lg</span><span>2rem</span><div class="nv-space-bar" style="width:2rem"></div></div>
  <div class="nv-space-row"><span>--nv-space-xl</span><span>3rem</span><div class="nv-space-bar" style="width:3rem"></div></div>
  <div class="nv-space-row"><span>--nv-cell / indent</span><span>1ch / 2ch</span><div class="nv-space-bar" style="width:2ch"></div></div>
  <div class="nv-space-row"><span>--nv-gutter</span><span>4ch</span><div class="nv-space-bar" style="width:4ch"></div></div>
  <div class="nv-space-row"><span>--nv-sidebar</span><span>24ch</span><div class="nv-space-bar" style="width:24ch"></div></div>
</div>
<!-- /raw -->

## VCS visual language

Dedicated primitives for changesets, Merkle trees, refs, tiers, and server-side land timelines.

<!-- raw -->
<div class="nv-changeset-card">
  <div class="nv-changeset-top">
    <span class="nv-cs-glyph">
      <span class="nv-cs-hex">c8b1024a9f01</span>
      <span class="nv-cs-gen">gen 1,002,200</span>
      <span class="nv-cs-delta-put">+1 Put</span>
      <span class="nv-cs-delta-del">-0 Del</span>
    </span>
    <span class="nv-ref-badge">ref: main</span>
    <span class="nv-tier-badge">rebased: true</span>
  </div>
  <div class="nv-changeset-rows">
    <span class="nv-changeset-k">parent</span><span>9f4c8b1e2a10</span>
    <span class="nv-changeset-k">author</span><span>swarm-07</span>
    <span class="nv-changeset-k">change</span><span>+ Put(crates/core/src/combine.rs, File, 44aa..81, 3104 B)</span>
  </div>
</div>

<div class="nv-tree">
  <div class="nv-tree-title">Merkle tree component (.nv-tree)</div>
  <div class="nv-tree-row" data-state="rewritten"><span class="nv-tree-branch"></span><span class="nv-tree-dir">/</span><span class="nv-tree-hash">tree 88a1..f0 (rewritten)</span></div>
  <div class="nv-tree-row" data-state="rewritten"><span class="nv-tree-branch">├── </span><span class="nv-tree-dir">crates/core/</span><span class="nv-tree-hash">tree c019..8e (rewritten)</span></div>
  <div class="nv-tree-row" data-state="shared"><span class="nv-tree-branch">└── </span><span class="nv-tree-dir">crates/stores/</span><span class="nv-tree-hash">tree 55ab..19 (shared)</span></div>
</div>

<div class="nv-timeline">
  <div class="nv-timeline-head">
    <strong>Land / Rebase timeline (.nv-timeline)</strong>
    <span class="nv-cs-gen">states: landed · rebase · cas · retry · conflict</span>
  </div>
  <div class="nv-timeline-steps">
    <div class="nv-timeline-step" data-status="rebase"><span class="nv-timeline-time">0.12 ms</span><span class="nv-timeline-actor">prepare</span><span>parallel 3-way resolution over 10,000 upstream changesets</span></div>
    <div class="nv-timeline-step" data-status="cas"><span class="nv-timeline-time">0.29 ms</span><span class="nv-timeline-actor">combine</span><span>one union root-tree rewrite + single RefStore CAS</span></div>
    <div class="nv-timeline-step" data-status="landed"><span class="nv-timeline-time">0.30 ms</span><span class="nv-timeline-actor">landed</span><span>0 Contended at 1,024 concurrent agents on one hot ref</span></div>
    <div class="nv-timeline-step" data-status="conflict"><span class="nv-timeline-time">alt</span><span class="nv-timeline-actor">conflict</span><span>HTTP 409 tag 6 naming overlapping paths</span></div>
  </div>
</div>
<!-- /raw -->

## Code block & CLI transcript

```rust title="crates/core/src/store.rs"
pub trait RefStore: Send + Sync {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError>;
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError>;
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError>;
}
```

```cli title="CLI transcript (.nv-cli) — copy extracts only $ commands"
# Sparse clone through segment daemon and land a change
$ nv clone http://127.0.0.1:7400 ./work --objects http://127.0.0.1:7402 --sparse crates/core
cloned main at 9f4c8b1e...: 16 files, fetched 19 objects (18420 bytes)
$ cd work && nv commit -m "chore: update" && nv land
ok: landed c8b1024a... on main (rebased false, attempts 1)
err: nv: conflict in 1 paths: shared.txt
```

## API endpoint card

```endpoint
method: POST
path: /v1/frames
tier: serve · cache · daemon · worker
desc: Batch-fetch up to objects_wants_max (4,096) self-contained compressed frames in request order, paged by objects_response_bytes_max (64 MiB).
request: u32 count, followed by count x (namespace_tag, 32-byte hash)
response: u32 answered_count, followed by answered_count x (0 missing | 1 + frame_bytes)
refusals: 400 Invalid | 413 Full (objects_wants_max) | 500 Corrupt | 503 Store
```

## Metrics & benchmark table

<!-- raw -->
<div class="nv-metrics">
  <div class="nv-metric"><span class="nv-metric-label">Scale</span><span class="nv-metric-value">10M files</span><span class="nv-metric-note">1,002,200 changesets on durable log: store</span></div>
  <div class="nv-metric"><span class="nv-metric-label">Daemon Hit Rate</span><span class="nv-metric-value">99.99%</span><span class="nv-metric-note">Segment-file daemon across 100 nodes</span></div>
  <div class="nv-metric"><span class="nv-metric-label">Canaries Caught</span><span class="nv-metric-value">24 / 24</span><span class="nv-metric-note">20 core + 4 store canaries in scripts/check</span></div>
</div>
<!-- /raw -->

| History depth (10M files) | commit+land p50 | p99 | Store gets |
| --- | --- | --- | --- |
| 1,000 changesets | 1.9 ms | 7.0 ms | 56.7 |
| 100,000 changesets | 1.9 ms | 4.5 ms | 62.4 |
| 1,000,000 changesets | 2.4 ms | 7.3 ms | 63.1 |

## Callouts

```callout note
**Note tone:** neutral informational context using `--nv-tier` cyan border.
```

```callout tip
**Tip tone:** recommended workflow guidance using `--nv-accent` emerald border.
```

```callout important
**Important tone:** architectural constraint or CAS invariant using `--nv-ref` orange border.
```

```callout warning
**Warning tone:** operational caveat (e.g. plain HTTP stores or Workers HTTPS proxy) using `--nv-warn` amber border.
```

```callout caution
**Caution tone:** refusal or destructive boundary using `--nv-danger` red border.
```

## Interactive tabs & keyboard hints

Use <kbd class="nv-kbd">←</kbd> and <kbd class="nv-kbd">→</kbd> (plus <kbd class="nv-kbd">Home</kbd> / <kbd class="nv-kbd">End</kbd>) to switch tabs with the keyboard.

````tabs
=== Serve
Runs authoritative mutations, per-ref land combining, and `FramedStore` compression over any `ObjectStore + RefStore`.
=== Cache
Regional in-memory LRU tier serving `/v1/frames` and `/v1/frame` with in-flight miss coalescing (99.00% hit rate at 100 nodes).
=== Daemon
Per-node append-only segment-file LRU tier (`DIR/NNNN.seg`, CRC-32, single-`pread` hits, 99.99% warm hit rate).
=== Workers
Edge `wasm32` step machine on Cloudflare Workers with R2 objects, a Durable Object land combiner, and Cache API CDN tier.
````

## Zoomable diagram frame

Click the diagram below to open the full-screen `<dialog>` viewer with zoom in, zoom out, reset, and <kbd class="nv-kbd">Esc</kbd> close.

```diagram land-combining
```

## Cards

<!-- raw -->
<div class="nv-cards">
  <a class="nv-card" href="/workers/">
    <span class="nv-card-title">Cloudflare Workers →</span>
    <span class="nv-card-desc">Deploy nanoversion at the edge with R2 and a Durable Object combiner.</span>
  </a>
  <a class="nv-card" href="/architecture/">
    <span class="nv-card-title">Architecture →</span>
    <span class="nv-card-desc">Inspect the tier chain, land combining, edge stack, and data model diagrams.</span>
  </a>
</div>
<!-- /raw -->
