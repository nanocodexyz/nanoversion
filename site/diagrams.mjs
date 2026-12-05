export const NV_MARK_SVG = `<svg class="nv-mark" viewBox="0 0 24 24" fill="none" aria-hidden="true">
  <rect x="4" y="17" width="4" height="4" fill="currentColor"/>
  <rect x="4" y="10" width="4" height="4" fill="currentColor"/>
  <rect class="nv-mark-accent" x="4" y="3" width="4" height="4" fill="var(--nv-accent)"/>
  <line x1="6" y1="7" x2="6" y2="17" stroke="currentColor" stroke-width="2"/>
  <path class="nv-mark-accent" d="M18 19V14L8 12" stroke="var(--nv-accent)" stroke-width="2" stroke-linecap="square" stroke-linejoin="miter"/>
  <path class="nv-mark-accent" d="M18 11V7L8 5" stroke="var(--nv-accent)" stroke-width="2" stroke-linecap="square" stroke-linejoin="miter"/>
  <rect x="16" y="17" width="4" height="4" fill="currentColor"/>
  <rect x="16" y="9" width="4" height="4" fill="currentColor"/>
</svg>`;

export const DIAGRAMS = {
  "tier-chain": {
    title: "Identical-RPC frame tiers and mutation path",
    caption: "Clients fetch compressed self-contained frames by hash through per-node segment daemon (99.99% warm) -> regional cache (99.00% at 100 nodes) -> authoritative serve (59.2 MiB full checkout vs 128.2 MiB git pack). Mutations go directly to any stateless serve process.",
    svg: `<svg class="nv-svg" viewBox="0 0 820 336" xmlns="http://www.w3.org/2000/svg" role="img" aria-label="Tier chain architecture diagram">
  <defs>
    <marker id="arr-tier" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-tier)"/></marker>
    <marker id="arr-acc" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-accent)"/></marker>
    <marker id="arr-ref" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-ref)"/></marker>
  </defs>
  <text x="16" y="22" font-size="11" class="s-tier" font-weight="700">WANT-ONLY FRAME &amp; OBJECT PATH (POST /v1/frames, GET /v1/frame, /v1/objects)</text>
  <text x="16" y="224" font-size="11" class="s-accent" font-weight="700">MUTATIONS &amp; QUERIES (commit, land via combiner, rebase, diff, history, blame, write)</text>
  <rect x="16" y="38" width="150" height="134" class="s-box"/>
  <text x="28" y="60" font-size="12" font-weight="700">Clients &amp; CI</text>
  <text x="28" y="79" font-size="11" class="s-muted">nv CLI (sparse)</text>
  <text x="28" y="95" font-size="11" class="s-muted">Unframer + dict</text>
  <text x="28" y="111" font-size="11" class="s-muted">Agent swarms</text>
  <line x1="28" y1="126" x2="154" y2="126" class="s-line"/>
  <text x="28" y="144" font-size="10" class="s-muted">.nv/cache (256 MiB)</text>
  <text x="28" y="158" font-size="10" class="s-muted">verifies SHA-256</text>
  <rect x="214" y="38" width="166" height="134" class="s-box-tier"/>
  <text x="226" y="60" font-size="12" font-weight="700" class="s-tier">nv-server daemon</text>
  <text x="226" y="79" font-size="11">Segment files (.seg)</text>
  <text x="226" y="95" font-size="11" class="s-muted">1 pread hit, CRC-32</text>
  <text x="226" y="111" font-size="11" class="s-muted">Coalesces misses</text>
  <line x1="226" y1="126" x2="368" y2="126" class="s-line"/>
  <text x="226" y="144" font-size="10" class="s-tier">99.99% warm hit rate</text>
  <text x="226" y="158" font-size="10" class="s-muted">--verify off default</text>
  <rect x="428" y="38" width="166" height="134" class="s-box-tier"/>
  <text x="440" y="60" font-size="12" font-weight="700" class="s-tier">nv-server cache</text>
  <text x="440" y="79" font-size="11">Regional memory LRU</text>
  <text x="440" y="95" font-size="11" class="s-muted">Opaque frame cache</text>
  <text x="440" y="111" font-size="11" class="s-muted">Isolates serve fleet</text>
  <line x1="440" y1="126" x2="582" y2="126" class="s-line"/>
  <text x="440" y="144" font-size="10" class="s-tier">99.00% @ 100 nodes</text>
  <text x="440" y="158" font-size="10" class="s-muted">--verify on default</text>
  <rect x="642" y="38" width="162" height="176" class="s-box-accent"/>
  <text x="654" y="60" font-size="12" font-weight="700" class="s-accent">nv-server serve</text>
  <text x="654" y="79" font-size="11">FramedStore + dict</text>
  <text x="654" y="95" font-size="11" class="s-muted">Per-ref combiner</text>
  <text x="654" y="111" font-size="11" class="s-muted">LZ77 + 12b Huffman</text>
  <text x="654" y="127" font-size="11" class="s-muted">Tree deltas (d&lt;=16)</text>
  <text x="654" y="143" font-size="11" class="s-muted">Diff/History/Blame</text>
  <line x1="654" y1="158" x2="792" y2="158" class="s-line"/>
  <text x="654" y="176" font-size="10" class="s-accent">59.2 MiB wire frames</text>
  <text x="654" y="192" font-size="10" class="s-muted">Stateless over store</text>
  <line x1="166" y1="102" x2="210" y2="102" class="s-line-tier" marker-end="url(#arr-tier)"/>
  <line x1="380" y1="102" x2="424" y2="102" class="s-line-tier" marker-end="url(#arr-tier)"/>
  <line x1="594" y1="102" x2="638" y2="102" class="s-line-tier" marker-end="url(#arr-tier)"/>
  <text x="172" y="94" font-size="9" class="s-tier">miss</text>
  <text x="386" y="94" font-size="9" class="s-tier">miss</text>
  <text x="600" y="94" font-size="9" class="s-tier">miss</text>
  <path d="M90,172 L90,242 L618,242 L618,192 L638,192" class="s-line-accent" marker-end="url(#arr-acc)"/>
  <text x="102" y="256" font-size="10" class="s-accent">POST /v1/blob, /v1/commit, /v1/land, /v1/write, GET /v1/diff, /v1/history, /v1/blame</text>
  <rect x="380" y="272" width="424" height="50" class="s-box-ref"/>
  <text x="394" y="293" font-size="12" font-weight="700" class="s-ref">ObjectStore (immutable frames) + RefStore (CAS)</text>
  <text x="394" y="311" font-size="11" class="s-muted">memory | dir: | log: | shards: | s3:// | postgres:// | Cloudflare R2+DO</text>
  <line x1="723" y1="214" x2="723" y2="268" class="s-line-ref" marker-end="url(#arr-ref)"/>
  <text x="731" y="248" font-size="10" class="s-ref">put / CAS</text>
</svg>`
  },
  "land-combining": {
    title: "Per-ref land combining (one CAS per batch)",
    caption: "Concurrent agents resolve against the current head in parallel (Repo::land_prepare), then enqueue into the ref lane mailbox. Repo::land_round stacks up to land_batch_max (512) disjoint candidates, performs one root tree rewrite, advances the ref with one CAS, and hands history derivation to a background thread.",
    svg: `<svg class="nv-svg" viewBox="0 0 820 340" xmlns="http://www.w3.org/2000/svg" role="img" aria-label="Per-ref land combining diagram">
  <defs>
    <marker id="lc-acc" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-accent)"/></marker>
    <marker id="lc-ref" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-ref)"/></marker>
    <marker id="lc-tier" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-tier)"/></marker>
    <marker id="lc-mut" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-middle)"/></marker>
  </defs>
  <text x="16" y="22" font-size="11" class="s-muted" font-weight="700">CALLER WORKER THREADS (PARALLEL)</text>
  <text x="242" y="22" font-size="11" class="s-tier" font-weight="700">PER-REF COMBINER LANE (1 THREAD / REF)</text>
  <text x="646" y="22" font-size="11" class="s-ref" font-weight="700">STORE &amp; ASYNC HISTORY</text>
  <rect x="16" y="38" width="184" height="58" class="s-box"/>
  <text x="28" y="58" font-size="11" font-weight="700">Agent 1..N (up to 1,024)</text>
  <text x="28" y="74" font-size="10" class="s-muted">commit_for_land (no trees)</text>
  <text x="28" y="88" font-size="10" class="s-accent">Repo::land_prepare()</text>
  <rect x="16" y="114" width="184" height="58" class="s-box"/>
  <text x="28" y="134" font-size="11" font-weight="700">Fast-path refusals</text>
  <text x="28" y="150" font-size="10" class="s-danger">409 Conflict (isolated)</text>
  <text x="28" y="164" font-size="10" class="s-tier">409 AlreadyPresent</text>
  <rect x="16" y="190" width="184" height="62" class="s-box-surface"/>
  <text x="28" y="210" font-size="11" font-weight="700">Bounded Mailbox</text>
  <text x="28" y="226" font-size="10" class="s-muted">mailbox_lands_max: 4096</text>
  <text x="28" y="242" font-size="10" class="s-muted">lanes_max: 1024 (413 Full)</text>
  <line x1="108" y1="96" x2="108" y2="110" class="s-line-dash" marker-end="url(#lc-mut)"/>
  <path d="M200,66 L218,66 L218,220 L204,220" class="s-line-accent" marker-end="url(#lc-acc)"/>
  <rect x="242" y="38" width="366" height="214" class="s-box-tier"/>
  <text x="256" y="60" font-size="12" font-weight="700" class="s-tier">Repo::land_round (drain &lt;= 512 prepared)</text>
  <text x="256" y="80" font-size="10">1. Read head once; check LandLog (1024 heads) for overlap</text>
  <text x="256" y="96" font-size="10" class="s-muted">   Reuse prepared candidate if disjoint; else re-resolve against head</text>
  <text x="256" y="116" font-size="10">2. Stack disjoint candidates: cs_1 -> cs_2 -> ... -> cs_k (top)</text>
  <text x="256" y="132" font-size="10" class="s-muted">   Overlapping candidate defers to next round; conflict refused alone</text>
  <text x="256" y="152" font-size="10" class="s-accent">3. One union root-tree rewrite via TreeCache (65,536 entries)</text>
  <text x="256" y="168" font-size="10" class="s-muted">   Lane overlay cache (65,536 objects) + decoded ancestry map</text>
  <line x1="256" y1="184" x2="594" y2="184" class="s-line"/>
  <text x="256" y="204" font-size="10" class="s-accent">0 Contended · 0 CAS retries at 128 &amp; 1,024 agents on one hot ref</text>
  <text x="256" y="220" font-size="10" class="s-muted">Intermediate trees &amp; pending history derive lazily if queried early</text>
  <text x="256" y="236" font-size="10" class="s-muted">Lost CAS (multi-server race) keeps resolved stack for next round</text>
  <line x1="200" y1="220" x2="238" y2="220" class="s-line-tier" marker-end="url(#lc-tier)"/>
  <rect x="646" y="38" width="158" height="98" class="s-box-ref"/>
  <text x="658" y="60" font-size="12" font-weight="700" class="s-ref">1 RefStore CAS</text>
  <text x="658" y="80" font-size="10">CAS(ref, head, top)</text>
  <text x="658" y="96" font-size="10" class="s-muted">Advances whole stack</text>
  <text x="658" y="112" font-size="10" class="s-muted">Replies per caller:</text>
  <text x="658" y="126" font-size="10" class="s-accent">(cs_i, prev_i)</text>
  <rect x="646" y="160" width="158" height="92" class="s-box-accent"/>
  <text x="658" y="182" font-size="12" font-weight="700" class="s-accent">History Thread</text>
  <text x="658" y="200" font-size="10">Repo::derive_history</text>
  <text x="658" y="216" font-size="10" class="s-muted">Channel cap: 64 jobs</text>
  <text x="658" y="232" font-size="10" class="s-muted">1 union history tree</text>
  <text x="658" y="246" font-size="10" class="s-muted">rewrite off the lane</text>
  <line x1="608" y1="86" x2="642" y2="86" class="s-line-ref" marker-end="url(#lc-ref)"/>
  <line x1="608" y1="206" x2="642" y2="206" class="s-line-accent" marker-end="url(#lc-acc)"/>
  <rect x="16" y="276" width="788" height="46" class="s-box"/>
  <text x="30" y="296" font-size="11" font-weight="700">Multi-server routing: clients hash(ref) mod N servers so one ref meets in one lane; different refs land in parallel.</text>
  <text x="30" y="313" font-size="10" class="s-muted">Even without routing, CAS keeps every server correct over one shared store (log:, S3, Postgres, or shards:).</text>
</svg>`
  },
  "edge-workers": {
    title: "Cloudflare Workers edge architecture (CDN + Worker + DO Combiner + R2)",
    caption: "Object GETs hit Cloudflare Cache API (global CDN tier), then isolate memory cache (32 MiB), then R2. Stateless queries and commits run the wasm32 step machine in any Worker isolate. Ref reads, lands, and writes route to the repo Durable Object (RepoObject), which combines up to 128 calls per batch before flushing to R2 and SQLite storage.",
    svg: `<svg class="nv-svg" viewBox="0 0 820 354" xmlns="http://www.w3.org/2000/svg" role="img" aria-label="Cloudflare Workers edge architecture diagram">
  <defs>
    <marker id="ew-acc" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-accent)"/></marker>
    <marker id="ew-ref" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-ref)"/></marker>
    <marker id="ew-tier" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-tier)"/></marker>
  </defs>
  <text x="16" y="22" font-size="11" class="s-tier" font-weight="700">OBJECT READ PATH (CDN CACHE TIER)</text>
  <text x="16" y="196" font-size="11" class="s-ref" font-weight="700">REF &amp; LAND MUTATION PATH (1 DURABLE OBJECT PER REPO)</text>
  <rect x="16" y="38" width="136" height="128" class="s-box"/>
  <text x="28" y="60" font-size="12" font-weight="700">nv / Clients</text>
  <text x="28" y="80" font-size="10" class="s-muted">/v1/... (default)</text>
  <text x="28" y="96" font-size="10" class="s-muted">/{repo}/v1/...</text>
  <line x1="28" y1="112" x2="140" y2="112" class="s-line"/>
  <text x="28" y="130" font-size="10" class="s-muted">Unchanged nv CLI</text>
  <text x="28" y="146" font-size="10" class="s-muted">(via plain HTTP or</text>
  <text x="28" y="158" font-size="10" class="s-muted">local TLS proxy)</text>
  <rect x="192" y="38" width="166" height="62" class="s-box-tier"/>
  <text x="204" y="58" font-size="11" font-weight="700" class="s-tier">Cloudflare Cache API</text>
  <text x="204" y="74" font-size="10">GET /v1/object, /v1/frame</text>
  <text x="204" y="88" font-size="10" class="s-muted">immutable, 1y max-age</text>
  <rect x="192" y="114" width="388" height="58" class="s-box-accent"/>
  <text x="204" y="134" font-size="11" font-weight="700" class="s-accent">Stateless Worker Isolate (crates/wasm step machine)</text>
  <text x="204" y="150" font-size="10">POST /v1/blob, /commit, /rebase, /merge, /frames · GET /diff, /history, /blame</text>
  <text x="204" y="164" font-size="10" class="s-muted">Isolate cache: CACHE_BYTES_MAX (32 MiB) · async R2 need/replay loop</text>
  <rect x="192" y="210" width="388" height="126" class="s-box-ref"/>
  <text x="204" y="232" font-size="12" font-weight="700" class="s-ref">RepoObject Durable Object (idFromName(repo))</text>
  <text x="204" y="250" font-size="10">Routes: GET /ref, /refs, /stats · POST /land, /ref, /write</text>
  <text x="204" y="266" font-size="10">Combiner drains up to BATCH_CALLS_MAX (128) -> POST /v1/edge/round</text>
  <text x="204" y="282" font-size="10" class="s-muted">Runs Repo::land_prepare + Repo::land_round inside wasm (0 Contended)</text>
  <text x="204" y="298" font-size="10" class="s-muted">Two-pool cache: REPO_CACHE_BYTES_MAX (64 MiB; 75% for &lt;=1 KiB metadata)</text>
  <text x="204" y="314" font-size="10" class="s-ref">1. Flush new objects to R2   2. Atomic SQLite storage put ref/{name}</text>
  <text x="204" y="328" font-size="10" class="s-muted">3,108 lands/s (1 agent), 594 lands/s (128 agents, batch 128, 0 refused)</text>
  <rect x="628" y="38" width="176" height="196" class="s-box"/>
  <text x="640" y="60" font-size="12" font-weight="700">Cloudflare R2</text>
  <text x="640" y="78" font-size="10" class="s-accent">binding: OBJECTS</text>
  <text x="640" y="96" font-size="10" class="s-muted">nanoversion-objects</text>
  <line x1="640" y1="110" x2="792" y2="110" class="s-line"/>
  <text x="640" y="128" font-size="10">Key layout (S3-compat):</text>
  <text x="640" y="144" font-size="10" class="s-tier">{repo}/{ns}/{hex}</text>
  <text x="640" y="164" font-size="10" class="s-muted">Parallel batch reads</text>
  <text x="640" y="180" font-size="10" class="s-muted">Flushed before any</text>
  <text x="640" y="196" font-size="10" class="s-muted">ref update commits</text>
  <text x="640" y="218" font-size="10" class="s-muted">Zero egress fees</text>
  <rect x="628" y="254" width="176" height="82" class="s-box-ref"/>
  <text x="640" y="276" font-size="11" font-weight="700" class="s-ref">DO SQLite Storage</text>
  <text x="640" y="294" font-size="10">ref/{name} -> 32B hash</text>
  <text x="640" y="310" font-size="10" class="s-muted">Loaded in memory;</text>
  <text x="640" y="324" font-size="10" class="s-muted">1 put per batch</text>
  <line x1="152" y1="68" x2="188" y2="68" class="s-line-tier" marker-end="url(#ew-tier)"/>
  <line x1="152" y1="142" x2="188" y2="142" class="s-line-accent" marker-end="url(#ew-acc)"/>
  <path d="M84,166 L84,272 L188,272" class="s-line-ref" marker-end="url(#ew-ref)"/>
  <line x1="358" y1="68" x2="624" y2="68" class="s-line-tier" marker-end="url(#ew-tier)"/>
  <text x="432" y="60" font-size="9" class="s-tier">CDN miss -> isolate -> R2</text>
  <line x1="580" y1="142" x2="624" y2="142" class="s-line-accent" marker-end="url(#ew-acc)"/>
  <path d="M580,236 L604,236 L604,200 L624,200" class="s-line-ref" marker-end="url(#ew-ref)"/>
  <line x1="580" y1="296" x2="624" y2="296" class="s-line-ref" marker-end="url(#ew-ref)"/>
</svg>`
  },
  "land-path": {
    title: "Single-candidate fallback land path (--land-combiner off or merge)",
    caption: "Without the combiner (or for merge changesets), Repo::land reads the ref, rebases in O(changes x depth) when the ref moved, and advances the ref with compare-and-swap, retrying up to land_attempts_max (16).",
    svg: `<svg class="nv-svg" viewBox="0 0 820 340" xmlns="http://www.w3.org/2000/svg" role="img" aria-label="Server-side land and compare-and-swap retry loop diagram">
  <defs>
    <marker id="lp-acc" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-accent)"/></marker>
    <marker id="lp-ref" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-ref)"/></marker>
    <marker id="lp-dan" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-danger)"/></marker>
    <marker id="lp-mut" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-middle)"/></marker>
  </defs>
  <rect x="16" y="28" width="144" height="72" class="s-box"/>
  <text x="28" y="50" font-size="11" font-weight="700">1. Request</text>
  <text x="28" y="68" font-size="10" class="s-muted">POST /v1/land</text>
  <text x="28" y="84" font-size="10" class="s-muted">ref + changeset id</text>
  <rect x="192" y="28" width="166" height="72" class="s-box-surface"/>
  <text x="204" y="50" font-size="11" font-weight="700">2. Read Ref Head</text>
  <text x="204" y="68" font-size="10" class="s-muted">head = get_ref(ref)</text>
  <text x="204" y="84" font-size="10" class="s-muted">attempt = 1..16</text>
  <rect x="390" y="28" width="196" height="72" class="s-box-tier"/>
  <text x="402" y="50" font-size="11" font-weight="700" class="s-tier">3. Rebase if Stale</text>
  <text x="402" y="68" font-size="10">head == first_parent?</text>
  <text x="402" y="84" font-size="10" class="s-muted">else 3-way path + diff3</text>
  <rect x="618" y="28" width="186" height="72" class="s-box-ref"/>
  <text x="630" y="50" font-size="11" font-weight="700" class="s-ref">4. RefStore CAS</text>
  <text x="630" y="68" font-size="10">CAS(ref, head, new)</text>
  <text x="630" y="84" font-size="10" class="s-muted">atomic single-row / ETag</text>
  <line x1="160" y1="64" x2="188" y2="64" class="s-line-accent" marker-end="url(#lp-acc)"/>
  <line x1="358" y1="64" x2="386" y2="64" class="s-line-accent" marker-end="url(#lp-acc)"/>
  <line x1="586" y1="64" x2="614" y2="64" class="s-line-ref" marker-end="url(#lp-ref)"/>
  <path d="M711,100 L711,144 L275,144 L275,104" class="s-line-dash" marker-end="url(#lp-mut)"/>
  <text x="415" y="138" font-size="10" class="s-warn">CAS lost (head moved concurrently) -> retry attempt + 1</text>
  <rect x="618" y="196" width="186" height="114" class="s-box-accent"/>
  <text x="630" y="218" font-size="12" font-weight="700" class="s-accent">200 Landed</text>
  <text x="630" y="238" font-size="10">changeset: Hash</text>
  <text x="630" y="254" font-size="10" class="s-muted">previous: Option&lt;Hash&gt;</text>
  <text x="630" y="270" font-size="10" class="s-muted">rebased: bool</text>
  <text x="630" y="286" font-size="10" class="s-muted">attempts: u32</text>
  <text x="630" y="302" font-size="10" class="s-accent">CAS succeeded</text>
  <rect x="390" y="196" width="196" height="114" class="s-box-danger"/>
  <text x="402" y="218" font-size="12" font-weight="700" class="s-danger">409 Conflict (tag 6)</text>
  <text x="402" y="238" font-size="10">paths: Vec&lt;Path&gt;</text>
  <text x="402" y="256" font-size="10" class="s-muted">Same line edited, binary</text>
  <text x="402" y="272" font-size="10" class="s-muted">collision, or file/dir</text>
  <text x="402" y="288" font-size="10" class="s-muted">clash without delete</text>
  <rect x="192" y="196" width="166" height="114" class="s-box"/>
  <text x="204" y="218" font-size="12" font-weight="700" class="s-tier">409 AlreadyPresent</text>
  <text x="204" y="238" font-size="10">tag 8 · onto: Hash</text>
  <text x="204" y="256" font-size="10" class="s-muted">All changes already</text>
  <text x="204" y="272" font-size="10" class="s-muted">in upstream head.</text>
  <text x="204" y="288" font-size="10" class="s-muted">nv advances base.</text>
  <rect x="16" y="196" width="144" height="114" class="s-box"/>
  <text x="28" y="218" font-size="12" font-weight="700" class="s-warn">429 Contended</text>
  <text x="28" y="238" font-size="10">tag 7 · attempts</text>
  <text x="28" y="256" font-size="10" class="s-muted">Exhausted retries</text>
  <text x="28" y="272" font-size="10" class="s-muted">(default 16).</text>
  <text x="28" y="288" font-size="10" class="s-muted">Safe to retry.</text>
  <line x1="756" y1="100" x2="756" y2="192" class="s-line-accent" marker-end="url(#lp-acc)"/>
  <text x="762" y="172" font-size="10" class="s-accent">win</text>
  <line x1="488" y1="100" x2="488" y2="192" class="s-line-dash" marker-end="url(#lp-dan)"/>
  <text x="494" y="172" font-size="10" class="s-danger">clash</text>
  <path d="M430,100 L430,164 L275,164 L275,192" class="s-line-dash" marker-end="url(#lp-mut)"/>
  <text x="284" y="178" font-size="10" class="s-tier">no-op</text>
  <path d="M230,100 L230,164 L88,164 L88,192" class="s-line-dash" marker-end="url(#lp-mut)"/>
  <text x="98" y="182" font-size="10" class="s-warn">&gt;16 tries</text>
</svg>`
  },
  "data-model": {
    title: "Immutable namespaces, derived data, dictionaries and mutable refs",
    caption: "Only Blobs and Changesets are authoritative input. Root trees, History trees, Ancestry skip lists, Blame, and trained Compression Dictionaries (Derived(200), pinned by ref nv/dictionary) are immutable objects stored as compressed frames.",
    svg: `<svg class="nv-svg" viewBox="0 0 820 356" xmlns="http://www.w3.org/2000/svg" role="img" aria-label="Nanoversion data model and derived data diagram">
  <defs>
    <marker id="dm-acc" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-accent)"/></marker>
    <marker id="dm-ref" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-ref)"/></marker>
    <marker id="dm-tier" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-tier)"/></marker>
  </defs>
  <rect x="16" y="24" width="180" height="106" class="s-box-ref"/>
  <text x="28" y="46" font-size="11" font-weight="700" class="s-ref">RefStore (mutable CAS)</text>
  <text x="28" y="66" font-size="11">main -> 9f4c...2a10</text>
  <text x="28" y="84" font-size="10" class="s-muted">deploy/prd -> 81b0...e4</text>
  <text x="28" y="100" font-size="10" class="s-tier">nv/dictionary -> dict</text>
  <text x="28" y="118" font-size="10" class="s-ref">Only mutable state</text>
  <rect x="242" y="24" width="268" height="148" class="s-box-accent"/>
  <text x="254" y="46" font-size="11" font-weight="700" class="s-accent">Namespace::Changeset (immutable)</text>
  <text x="254" y="66" font-size="10" class="s-muted">key = SHA-256(Changeset::encode)</text>
  <line x1="254" y1="76" x2="498" y2="76" class="s-line"/>
  <text x="254" y="94" font-size="11">parents: [0..2 Hash]</text>
  <text x="254" y="110" font-size="11">author, message, time_ms</text>
  <text x="254" y="126" font-size="11">changes (sorted by path):</text>
  <text x="266" y="142" font-size="10" class="s-accent">+ Put(path, File|Exec|Link, blob, bytes)</text>
  <text x="266" y="158" font-size="10" class="s-danger">- Delete(path)</text>
  <rect x="556" y="24" width="248" height="106" class="s-box"/>
  <text x="568" y="46" font-size="11" font-weight="700">Namespace::Blob (immutable)</text>
  <text x="568" y="66" font-size="10" class="s-muted">key = SHA-256(raw uncompressed bytes)</text>
  <text x="568" y="84" font-size="10" class="s-muted">Stored as compressed frames (0xF7)</text>
  <text x="568" y="100" font-size="10" class="s-tier">Dictionary: Derived(200) (64 KiB)</text>
  <text x="568" y="118" font-size="10" class="s-muted">Verified on read and on fetch</text>
  <line x1="196" y1="68" x2="238" y2="68" class="s-line-ref" marker-end="url(#dm-ref)"/>
  <line x1="510" y1="68" x2="552" y2="68" class="s-line-accent" marker-end="url(#dm-acc)"/>
  <text x="515" y="60" font-size="9" class="s-muted">blob id</text>
  <text x="16" y="210" font-size="11" font-weight="700" class="s-tier">DERIVED DATA (deterministic, reproducible from Blobs + Changesets alone)</text>
  <rect x="16" y="224" width="188" height="114" class="s-box-tier"/>
  <text x="28" y="244" font-size="11" font-weight="700" class="s-tier">Derived(1) Root Tree</text>
  <text x="28" y="262" font-size="10" class="s-muted">key = changeset id</text>
  <text x="28" y="280" font-size="10">Points to Namespace::Tree</text>
  <text x="28" y="296" font-size="10" class="s-muted">Delta-framed (d&lt;=16) in</text>
  <text x="28" y="312" font-size="10" class="s-muted">store; full frame on wire</text>
  <rect x="218" y="224" width="188" height="114" class="s-box-tier"/>
  <text x="230" y="244" font-size="11" font-weight="700" class="s-tier">Derived(2) History Tree</text>
  <text x="230" y="262" font-size="10" class="s-muted">key = changeset id</text>
  <text x="230" y="280" font-size="10">Stores last-touch cs id</text>
  <text x="230" y="296" font-size="10" class="s-muted">per path; built off-lane</text>
  <text x="230" y="312" font-size="10" class="s-muted">or lazily on first query</text>
  <rect x="420" y="224" width="188" height="114" class="s-box-tier"/>
  <text x="432" y="244" font-size="11" font-weight="700" class="s-tier">Derived(3) Ancestry</text>
  <text x="432" y="262" font-size="10" class="s-muted">key = changeset id</text>
  <text x="432" y="280" font-size="10">generation, depth, merges</text>
  <text x="432" y="296" font-size="10" class="s-muted">Power-of-2 skip list</text>
  <text x="432" y="312" font-size="10" class="s-muted">12 µs over 1M history</text>
  <rect x="622" y="224" width="182" height="114" class="s-box-tier"/>
  <text x="634" y="244" font-size="11" font-weight="700" class="s-tier">Derived(4) Blame</text>
  <text x="634" y="262" font-size="10" class="s-muted">key = H(cs id, path)</text>
  <text x="634" y="280" font-size="10">Computed once per touch</text>
  <text x="634" y="296" font-size="10" class="s-muted">from prior blame + diff;</text>
  <text x="634" y="312" font-size="10" class="s-muted">15 µs warm @ 1M depth</text>
  <path d="M376,172 L376,192 M110,192 L713,192" class="s-line-tier"/>
  <line x1="110" y1="192" x2="110" y2="220" class="s-line-tier" marker-end="url(#dm-tier)"/>
  <line x1="312" y1="192" x2="312" y2="220" class="s-line-tier" marker-end="url(#dm-tier)"/>
  <line x1="514" y1="192" x2="514" y2="220" class="s-line-tier" marker-end="url(#dm-tier)"/>
  <line x1="713" y1="192" x2="713" y2="220" class="s-line-tier" marker-end="url(#dm-tier)"/>
</svg>`
  }
};
