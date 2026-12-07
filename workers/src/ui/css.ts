import { CSS_BASE, CSS_CLASSES, CSS_RULES } from "./assets";

export const CSS_SLOT = "/*nv-css*/";
const CLASS_ATTR = / class="([^"]*)"/g;
const ZYZZ_TOKEN = /^z[_-]/;
const encoder = new TextEncoder();
let classes: Map<string, string> | null = null;
let rulesOf: Map<string, number[]> | null = null;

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

export class Styler {
  private used = new Set<string>();
  private sent = new Uint8Array(CSS_RULES.length);
  private due: number[] = [];

  rewrite(html: string): string {
    const [names, rules] = tables();
    return html.replace(CLASS_ATTR, (_, value: string) => {
      let out = "";
      for (const token of value.split(" ")) {
        if (token === "") continue;
        const name = names.get(token) ?? (ZYZZ_TOKEN.test(token) ? "" : token);
        if (name === "") continue;
        out = out === "" ? name : out + " " + name;
        if (this.used.has(name)) continue;
        this.used.add(name);
        for (const index of rules.get(name) ?? []) {
          if (this.sent[index] === 0) {
            this.sent[index] = 1;
            this.due.push(index);
          }
        }
      }
      return out === "" ? "" : ' class="' + out + '"';
    });
  }

  take(): string {
    if (this.due.length === 0) return "";
    this.due.sort((left, right) => left - right);
    let css = "";
    for (const index of this.due) css += CSS_RULES[index][1];
    this.due = [];
    return css;
  }
}

export function styled(body: ReadableStream<Uint8Array>, isFragment: boolean, shellEnd: string): ReadableStream<Uint8Array> {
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
      const css = CSS_BASE + styler.take();
      const out = isFragment ? "<style>" + css + "</style>" + held : held.replace(CSS_SLOT, () => css);
      held = "";
      controller.enqueue(encoder.encode(out));
      return;
    }
    const css = styler.take();
    if (html === "" && css === "") return;
    controller.enqueue(encoder.encode(css === "" ? html : "<style>" + css + "</style>" + html));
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
