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
    title: "Identical-RPC object tiers and mutation path",
    caption: "Clients ask for immutable objects by hash through per-node daemon -> regional cache -> authoritative serve. Mutations and metadata queries go straight to any stateless serve instance over the shared ObjectStore and RefStore.",
    svg: `<svg class="nv-svg" viewBox="0 0 820 330" xmlns="http://www.w3.org/2000/svg" role="img" aria-label="Tier chain architecture diagram">
  <defs>
    <marker id="arr-tier" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
      <path d="M0,1 L9,5 L0,9 z" fill="var(--nv-tier)"/>
    </marker>
    <marker id="arr-acc" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
      <path d="M0,1 L9,5 L0,9 z" fill="var(--nv-accent)"/>
    </marker>
    <marker id="arr-ref" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
      <path d="M0,1 L9,5 L0,9 z" fill="var(--nv-ref)"/>
    </marker>
  </defs>
  <text x="16" y="24" font-size="11" class="s-tier" font-weight="700">WANT-ONLY OBJECT PATH (GET /v1/object/..., POST /v1/objects)</text>
  <text x="16" y="218" font-size="11" class="s-accent" font-weight="700">MUTATIONS &amp; QUERIES (commit, land, rebase, diff, history, blame, write)</text>
  <rect x="16" y="42" width="150" height="126" class="s-box"/>
  <text x="28" y="64" font-size="12" font-weight="700">Clients &amp; CI</text>
  <text x="28" y="84" font-size="11" class="s-muted">nv CLI (sparse)</text>
  <text x="28" y="100" font-size="11" class="s-muted">CI / no-checkout</text>
  <text x="28" y="116" font-size="11" class="s-muted">Agent swarms</text>
  <line x1="28" y1="130" x2="154" y2="130" class="s-line"/>
  <text x="28" y="148" font-size="10" class="s-muted">.nv/cache (256 MiB)</text>
  <text x="28" y="160" font-size="10" class="s-muted">verifies SHA-256</text>
  <rect x="214" y="42" width="166" height="126" class="s-box-tier"/>
  <text x="226" y="64" font-size="12" font-weight="700" class="s-tier">nv-server daemon</text>
  <text x="226" y="84" font-size="11">Per-node on-disk LRU</text>
  <text x="226" y="100" font-size="11" class="s-muted">Coalesces in-flight</text>
  <text x="226" y="116" font-size="11" class="s-muted">misses into 1 fetch</text>
  <line x1="226" y1="130" x2="368" y2="130" class="s-line"/>
  <text x="226" y="148" font-size="10" class="s-tier">99.97% warm hit rate</text>
  <text x="226" y="160" font-size="10" class="s-muted">GET /v1/stats, /health</text>
  <rect x="428" y="42" width="166" height="126" class="s-box-tier"/>
  <text x="440" y="64" font-size="12" font-weight="700" class="s-tier">nv-server cache</text>
  <text x="440" y="84" font-size="11">Regional memory LRU</text>
  <text x="440" y="100" font-size="11" class="s-muted">Isolates serve from</text>
  <text x="440" y="116" font-size="11" class="s-muted">checkout bursts</text>
  <line x1="440" y1="130" x2="582" y2="130" class="s-line"/>
  <text x="440" y="148" font-size="10" class="s-tier">1 - 1/nodes hit rate</text>
  <text x="440" y="160" font-size="10" class="s-muted">identical object RPC</text>
  <rect x="642" y="42" width="162" height="170" class="s-box-accent"/>
  <text x="654" y="64" font-size="12" font-weight="700" class="s-accent">nv-server serve</text>
  <text x="654" y="84" font-size="11">Stateless fleet</text>
  <text x="654" y="100" font-size="11" class="s-muted">Object endpoints</text>
  <text x="654" y="116" font-size="11" class="s-muted">Commit / Rebase</text>
  <text x="654" y="132" font-size="11" class="s-muted">Land / Merge / Diff</text>
  <text x="654" y="148" font-size="11" class="s-muted">History / Blame</text>
  <line x1="654" y1="164" x2="792" y2="164" class="s-line"/>
  <text x="654" y="182" font-size="10" class="s-accent">Derives trees lazily</text>
  <text x="654" y="196" font-size="10" class="s-muted">No local repo state</text>
  <line x1="166" y1="102" x2="210" y2="102" class="s-line-tier" marker-end="url(#arr-tier)"/>
  <line x1="380" y1="102" x2="424" y2="102" class="s-line-tier" marker-end="url(#arr-tier)"/>
  <line x1="594" y1="102" x2="638" y2="102" class="s-line-tier" marker-end="url(#arr-tier)"/>
  <text x="172" y="94" font-size="9" class="s-tier">miss</text>
  <text x="386" y="94" font-size="9" class="s-tier">miss</text>
  <text x="600" y="94" font-size="9" class="s-tier">miss</text>
  <path d="M90,168 L90,236 L618,236 L618,188 L638,188" class="s-line-accent" marker-end="url(#arr-acc)"/>
  <text x="102" y="250" font-size="10" class="s-accent">POST /v1/blob, /v1/commit, /v1/land, /v1/write, GET /v1/diff, /v1/history, /v1/blame</text>
  <rect x="428" y="266" width="376" height="50" class="s-box-ref"/>
  <text x="442" y="287" font-size="12" font-weight="700" class="s-ref">ObjectStore (immutable puts) + RefStore (CAS)</text>
  <text x="442" y="305" font-size="11" class="s-muted">memory | dir: | log: | shards: | s3:// | postgres:// | Cloudflare</text>
  <line x1="723" y1="212" x2="723" y2="262" class="s-line-ref" marker-end="url(#arr-ref)"/>
  <text x="731" y="244" font-size="10" class="s-ref">put / CAS</text>
</svg>`
  },
  "land-path": {
    title: "Lock-free server-side land path",
    caption: "Agents commit against a possibly stale base. On land, nv-server reads the ref, rebases in O(changes x depth) when the ref moved, and advances the ref with a single compare-and-swap. A lost CAS retries up to land_attempts_max (16).",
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
    title: "Immutable namespaces, derived data and mutable refs",
    caption: "Only Blobs and Changesets are authoritative input. Root trees, History trees, Ancestry skip lists, and Blame are deterministic recursive functions of a changeset and its parents, cached forever under Derived(1..4).",
    svg: `<svg class="nv-svg" viewBox="0 0 820 350" xmlns="http://www.w3.org/2000/svg" role="img" aria-label="Nanoversion data model and derived data diagram">
  <defs>
    <marker id="dm-acc" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-accent)"/></marker>
    <marker id="dm-ref" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-ref)"/></marker>
    <marker id="dm-tier" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L9,5 L0,9 z" fill="var(--nv-tier)"/></marker>
  </defs>
  <rect x="16" y="24" width="176" height="90" class="s-box-ref"/>
  <text x="28" y="46" font-size="11" font-weight="700" class="s-ref">RefStore (mutable CAS)</text>
  <text x="28" y="66" font-size="11">main -> 9f4c...2a10</text>
  <text x="28" y="84" font-size="10" class="s-muted">deploy/prd -> 81b0...e4</text>
  <text x="28" y="102" font-size="10" class="s-ref">Only mutable state</text>
  <rect x="242" y="24" width="268" height="148" class="s-box-accent"/>
  <text x="254" y="46" font-size="11" font-weight="700" class="s-accent">Namespace::Changeset (immutable)</text>
  <text x="254" y="66" font-size="10" class="s-muted">key = SHA-256(Changeset::encode)</text>
  <line x1="254" y1="76" x2="498" y2="76" class="s-line"/>
  <text x="254" y="94" font-size="11">parents: [0..2 Hash]</text>
  <text x="254" y="110" font-size="11">author, message, time_ms</text>
  <text x="254" y="126" font-size="11">changes (sorted by path):</text>
  <text x="266" y="142" font-size="10" class="s-accent">+ Put(path, File|Exec|Link, blob, bytes)</text>
  <text x="266" y="158" font-size="10" class="s-danger">- Delete(path)</text>
  <rect x="560" y="24" width="244" height="90" class="s-box"/>
  <text x="572" y="46" font-size="11" font-weight="700">Namespace::Blob (immutable)</text>
  <text x="572" y="66" font-size="10" class="s-muted">key = SHA-256(raw bytes)</text>
  <text x="572" y="84" font-size="10" class="s-muted">Content-addressed file payloads</text>
  <text x="572" y="102" font-size="10" class="s-muted">Verified on read and on fetch</text>
  <line x1="192" y1="68" x2="238" y2="68" class="s-line-ref" marker-end="url(#dm-ref)"/>
  <line x1="510" y1="68" x2="556" y2="68" class="s-line-accent" marker-end="url(#dm-acc)"/>
  <text x="515" y="60" font-size="9" class="s-muted">blob id</text>
  <text x="16" y="206" font-size="11" font-weight="700" class="s-tier">DERIVED DATA (deterministic, reproducible from Blobs + Changesets alone)</text>
  <rect x="16" y="220" width="188" height="110" class="s-box-tier"/>
  <text x="28" y="240" font-size="11" font-weight="700" class="s-tier">Derived(1) Root Tree</text>
  <text x="28" y="258" font-size="10" class="s-muted">key = changeset id</text>
  <text x="28" y="276" font-size="10">Points to Namespace::Tree</text>
  <text x="28" y="292" font-size="10" class="s-muted">Rewrites only changed</text>
  <text x="28" y="308" font-size="10" class="s-muted">dirs -> O(changes x depth)</text>
  <rect x="218" y="220" width="188" height="110" class="s-box-tier"/>
  <text x="230" y="240" font-size="11" font-weight="700" class="s-tier">Derived(2) History Tree</text>
  <text x="230" y="258" font-size="10" class="s-muted">key = changeset id</text>
  <text x="230" y="276" font-size="10">Stores last-touch cs id</text>
  <text x="230" y="292" font-size="10" class="s-muted">per path; jumps directly</text>
  <text x="230" y="308" font-size="10" class="s-muted">to prior change of path</text>
  <rect x="420" y="220" width="188" height="110" class="s-box-tier"/>
  <text x="432" y="240" font-size="11" font-weight="700" class="s-tier">Derived(3) Ancestry</text>
  <text x="432" y="258" font-size="10" class="s-muted">key = changeset id</text>
  <text x="432" y="276" font-size="10">generation, depth, merges</text>
  <text x="432" y="292" font-size="10" class="s-muted">Power-of-2 skip list</text>
  <text x="432" y="308" font-size="10" class="s-muted">O(log n) ancestor / LCA</text>
  <rect x="622" y="220" width="182" height="110" class="s-box-tier"/>
  <text x="634" y="240" font-size="11" font-weight="700" class="s-tier">Derived(4) Blame</text>
  <text x="634" y="258" font-size="10" class="s-muted">key = H(cs id, path)</text>
  <text x="634" y="276" font-size="10">Computed only at commits</text>
  <text x="634" y="292" font-size="10" class="s-muted">that touched the path,</text>
  <text x="634" y="308" font-size="10" class="s-muted">from prior blame + diff</text>
  <path d="M376,172 L376,188 M110,188 L713,188" class="s-line-tier"/>
  <line x1="110" y1="188" x2="110" y2="216" class="s-line-tier" marker-end="url(#dm-tier)"/>
  <line x1="312" y1="188" x2="312" y2="216" class="s-line-tier" marker-end="url(#dm-tier)"/>
  <line x1="514" y1="188" x2="514" y2="216" class="s-line-tier" marker-end="url(#dm-tier)"/>
  <line x1="713" y1="188" x2="713" y2="216" class="s-line-tier" marker-end="url(#dm-tier)"/>
</svg>`
  }
};
