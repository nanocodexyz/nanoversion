export type Child = Node | string | number | null | undefined | false | Child[];

export function h<K extends keyof HTMLElementTagNameMap>(tag: K, attrs: Record<string, unknown> | null = null, ...children: Child[]): HTMLElementTagNameMap[K] {
  const element = document.createElement(tag);
  if (attrs) {
    for (const [name, value] of Object.entries(attrs)) {
      if (value === null || value === undefined || value === false) continue;
      if (name.startsWith("on") && typeof value === "function") element.addEventListener(name.slice(2), value as EventListener);
      else if (name === "class") element.className = String(value);
      else element.setAttribute(name, value === true ? "" : String(value));
    }
  }
  append(element, children);
  return element;
}

export function append(parent: Node, children: Child[]): void {
  for (const child of children) {
    if (child === null || child === undefined || child === false) continue;
    if (Array.isArray(child)) append(parent, child);
    else parent.appendChild(typeof child === "object" ? child : document.createTextNode(String(child)));
  }
}

export function clear(element: Element, ...children: Child[]): void {
  element.replaceChildren();
  append(element, children);
}

export function short(id: string | null | undefined): string {
  return id ? id.slice(0, 10) : "";
}

export function firstLine(message: string): string {
  const line = message.split("\n", 1)[0].trim();
  return line === "" ? "(no message)" : line;
}

export function ago(ms: number): string {
  const seconds = Math.max(0, Math.round((Date.now() - ms) / 1000));
  if (seconds < 5) return "just now";
  if (seconds < 60) return seconds + "s ago";
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return minutes + "m ago";
  const hours = Math.round(minutes / 60);
  if (hours < 48) return hours + "h ago";
  const days = Math.round(hours / 24);
  if (days < 60) return days + "d ago";
  return new Date(ms).toISOString().slice(0, 10);
}

export function timeEl(ms: number): HTMLElement {
  return h("time", { datetime: new Date(ms).toISOString(), title: new Date(ms).toLocaleString(), "data-ms": ms }, ago(ms));
}

export function refreshTimes(root: ParentNode = document): void {
  for (const element of root.querySelectorAll<HTMLElement>("time[data-ms]")) element.textContent = ago(Number(element.dataset.ms));
}

export function bytes(count: number): string {
  if (count < 1024) return count + " B";
  if (count < 1024 * 1024) return (count / 1024).toFixed(1) + " KB";
  return (count / 1024 / 1024).toFixed(1) + " MB";
}

export function encodePath(path: string): string {
  return path.split("/").map(encodeURIComponent).join("/");
}

export function avatar(name: string): HTMLElement {
  let hash = 0;
  for (let index = 0; index < name.length; index++) hash = (hash * 31 + name.charCodeAt(index)) >>> 0;
  const letter = (name.trim()[0] ?? "?").toUpperCase();
  return h("span", { class: "avatar", style: "--hue:" + (hash % 360), "aria-hidden": "true" }, letter);
}

export function spinner(label = "Loading"): HTMLElement {
  return h("div", { class: "loading", role: "status" }, h("span", { class: "spin" }), label);
}

export function errorBox(error: unknown): HTMLElement {
  return h("div", { class: "error" }, String(error instanceof Error ? error.message : error));
}
