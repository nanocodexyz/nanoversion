import { CSS_BASE, CSS_CLASSES, CSS_RULES } from "./assets";

export const CSS_SLOT = "/*nv-css*/";
const CLASS_ATTR = / class="([^"]*)"/g;
const PATH_ATTR = / d="([^"]*)"/g;
const TIME_TAG = /<time [^>]*data-ms=[^>]*>/g;
const TIME_STAMP = / dateTime="[^"]*"/;
const PATH_POINT = /^([ML])([-\d.]+),([-\d.]+)$/;
const PATH_TRAILING_ZERO = /(\d)\.0(?=[,LMZ]|$)/g;
const ZYZZ_TOKEN = /^z[_-]/;
const ALIAS_HASH_DIGITS = 4;
const ALIAS_MEMBERS_MIN = 2;
const CHAINS_MAX = 4096;
const FNV_OFFSET = 0x811c9dc5;
const FNV_PRIME = 0x01000193;
const encoder = new TextEncoder();

function trimPath(d: string): string {
  const parts = d.replace(PATH_TRAILING_ZERO, "$1").split(/(?=[MLZ])/);
  const points = parts.map((part) => PATH_POINT.exec(part));
  const kept: string[] = [];
  for (let at = 0; at < parts.length; at++) {
    const here = points[at];
    const before = at > 0 ? points[at - 1] : null;
    const after = at + 1 < parts.length ? points[at + 1] : null;
    if (here !== null && before !== null && here[1] === "L" && before[2] === here[2] && before[3] === here[3]) continue;
    if (here !== null && before !== null && after !== null && here[1] === "L" && after[1] === "L" && before[3] === here[3] && here[3] === after[3] && +before[2] < +here[2] && +here[2] < +after[2]) continue;
    kept.push(parts[at]);
  }
  return kept.join("");
}

interface Alias {
  name: string;
  css: string;
  key: number;
  extras: number[];
}

interface Chain {
  out: string;
  names: string[];
  alias: Alias | null;
}

let classes: Map<string, string> | null = null;
let rulesOf: Map<string, number[]> | null = null;
const chains = new Map<string, Chain>();
const aliasOwner = new Map<string, string>();

function tables(): [Map<string, string>, Map<string, number[]>] {
  if (classes === null || rulesOf === null) {
    classes = new Map(Object.entries(CSS_CLASSES));
    rulesOf = new Map();
    CSS_RULES.forEach(([names], index) => {
      for (const name of names.split(" ")) {
        const list = rulesOf!.get(name);
        if (list === undefined) rulesOf!.set(name, [index]);
        else list.push(index);
      }
    });
  }
  return [classes, rulesOf];
}

function aliasName(key: string): string {
  let hash = FNV_OFFSET;
  for (let at = 0; at < key.length; at++) hash = Math.imul(hash ^ key.charCodeAt(at), FNV_PRIME) >>> 0;
  return "c" + hash.toString(36).padStart(ALIAS_HASH_DIGITS, "0").slice(-ALIAS_HASH_DIGITS);
}

function mergeNested(text: string): string {
  const blocks: [string, string][] = [];
  let depth = 0;
  let start = 0;
  let quote = "";
  let open = -1;
  for (let at = 0; at < text.length; at++) {
    const char = text[at];
    if (quote !== "") {
      if (char === quote) quote = "";
    } else if (char === '"' || char === "'") quote = char;
    else if (char === "{") {
      if (depth++ === 0) open = at;
    } else if (char === "}" && --depth === 0) {
      const head = text.slice(start, open);
      const inner = text.slice(open + 1, at);
      const last = blocks[blocks.length - 1];
      if (last !== undefined && last[0] === head) last[1] += (last[1].endsWith("}") ? "" : ";") + inner;
      else blocks.push([head, inner]);
      start = at + 1;
    }
  }
  return blocks.map(([head, inner]) => head + "{" + (inner.includes("{") ? mergeNested(inner) : inner) + "}").join("");
}

function isKeyframes(css: string): boolean {
  return css.startsWith("@keyframes");
}

function buildAlias(names: string[], rules: Map<string, number[]>): [Alias | null, string[]] {
  const plain: [number, string][] = [];
  const nested: [number, string][] = [];
  const keep: string[] = [];
  const extras: number[] = [];
  let low = Infinity;
  let high = -1;
  const special: number[] = [];
  for (const name of names) {
    const own = rules.get(name);
    let kept = own === undefined;
    for (const index of own ?? []) {
      const [owners, css] = CSS_RULES[index];
      if (owners === name && css.startsWith("." + name + "{") && css.endsWith("}")) {
        const body = css.slice(name.length + 2, -1);
        (body.includes("{") ? nested : plain).push([index, body]);
        if (index < low) low = index;
        if (index > high) high = index;
      } else if (isKeyframes(css)) extras.push(index);
      else {
        kept = true;
        special.push(index);
        extras.push(index);
      }
    }
    if (kept) keep.push(name);
  }
  if (plain.length + nested.length < ALIAS_MEMBERS_MIN) return [null, names];
  for (const index of special) if (index > low && index < high) return [null, names];
  const key = names.slice().sort().join(" ");
  const name = aliasName(key);
  const owner = aliasOwner.get(name);
  if (owner !== undefined && owner !== key) return [null, names];
  aliasOwner.set(name, key);
  plain.sort((left, right) => left[0] - right[0]);
  nested.sort((left, right) => left[0] - right[0]);
  let body = plain.map((entry) => entry[1]).join(";");
  if (nested.length > 0) body += (body === "" ? "" : ";") + mergeNested(nested.map((entry) => entry[1]).join(""));
  return [{ name, css: "." + name + "{" + body + "}", key: high + 0.5, extras }, [name, ...keep]];
}

function chainOf(value: string): Chain {
  const known = chains.get(value);
  if (known !== undefined) return known;
  const [map, rules] = tables();
  const names: string[] = [];
  for (const token of value.split(" ")) {
    if (token === "") continue;
    const name = map.get(token) ?? (ZYZZ_TOKEN.test(token) ? "" : token);
    if (name !== "" && !names.includes(name)) names.push(name);
  }
  const [alias, out] = buildAlias(names, rules);
  const chain: Chain = { out: out.join(" "), names, alias };
  if (chains.size >= CHAINS_MAX) chains.clear();
  chains.set(value, chain);
  return chain;
}

export class Styler {
  private used = new Set<string>();
  private seen = new Set<Chain>();
  private sent = new Uint8Array(CSS_RULES.length);
  private due: [number, string][] = [];

  private rule(index: number): void {
    if (this.sent[index] === 0) {
      this.sent[index] = 1;
      this.due.push([index, CSS_RULES[index][1]]);
    }
  }

  rewrite(html: string): string {
    const [, rules] = tables();
    return html
      .replace(CLASS_ATTR, (_, value: string) => {
        const chain = chainOf(value);
        if (chain.out === "") return "";
        if (this.seen.has(chain)) return ' class="' + chain.out + '"';
        this.seen.add(chain);
        const alias = chain.alias;
        if (alias !== null) {
          if (!this.used.has(alias.name)) {
            this.used.add(alias.name);
            this.due.push([alias.key, alias.css]);
          }
          for (const index of alias.extras) this.rule(index);
        } else {
          for (const name of chain.names) {
            if (this.used.has(name)) continue;
            this.used.add(name);
            for (const index of rules.get(name) ?? []) this.rule(index);
          }
        }
        return ' class="' + chain.out + '"';
      })
      .replace(TIME_TAG, (tag: string) => tag.replace(TIME_STAMP, ""))
      .replace(PATH_ATTR, (_, d: string) => ' d="' + trimPath(d) + '"');
  }

  take(): string {
    if (this.due.length === 0) return "";
    this.due.sort((left, right) => left[0] - right[0]);
    let css = "";
    for (const [, rule] of this.due) css += rule;
    this.due = [];
    return css;
  }
}

const RAW_REF = /<!--nv:(\d+)-->/g;

export class RawHtml {
  private items: string[] = [];

  add(html: string): string {
    this.items.push(html);
    return "<!--nv:" + (this.items.length - 1) + "-->";
  }

  expand(html: string): string {
    if (this.items.length === 0 || !html.includes("<!--nv:")) return html;
    return html.replace(RAW_REF, (_, index: string) => this.items[+index] ?? "");
  }
}

export function styled(body: ReadableStream<Uint8Array>, isFragment: boolean, shellEnd: string, raws: RawHtml = new RawHtml()): ReadableStream<Uint8Array> {
  const styler = new Styler();
  const decoder = new TextDecoder();
  let carry = "";
  let held = "";
  let open = false;
  const emit = (html: string, controller: TransformStreamDefaultController<Uint8Array>, end: boolean) => {
    if (!open) {
      held += html;
      if (!end && (isFragment || !held.includes(shellEnd))) return;
      open = true;
      const css = (isFragment ? "" : CSS_BASE) + styler.take();
      const out = isFragment ? (css === "" ? held : "<style>" + css + "</style>" + held) : held.replace(CSS_SLOT, () => css);
      held = "";
      controller.enqueue(encoder.encode(raws.expand(out)));
      return;
    }
    const css = styler.take();
    if (html === "" && css === "") return;
    controller.enqueue(encoder.encode(raws.expand(css === "" ? html : "<style>" + css + "</style>" + html)));
  };
  return body.pipeThrough(
    new TransformStream<Uint8Array, Uint8Array>({
      transform(chunk, controller) {
        const text = carry + decoder.decode(chunk, { stream: true });
        const cut = text.lastIndexOf(">") + 1;
        carry = text.slice(cut);
        emit(styler.rewrite(text.slice(0, cut)), controller, false);
      },
      flush(controller) {
        emit(styler.rewrite(carry + decoder.decode()), controller, true);
      },
    }),
  );
}
