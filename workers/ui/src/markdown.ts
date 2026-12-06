import { renderToHtml } from "@pierre/words/no-math";

const decoder = new TextDecoder();
const SAFE_URL = /^(https?:|mailto:|#|\/|\.{0,2}[^:]*$)/i;

export function renderMarkdown(source: string, resolve: (relative: string, image: boolean) => string | null): DocumentFragment {
  const html = decoder.decode(renderToHtml(source, { skipHtml: true }));
  const template = document.createElement("template");
  template.innerHTML = html;
  const root = template.content;
  for (const element of root.querySelectorAll("script,style,iframe,object,embed,form")) element.remove();
  for (const element of root.querySelectorAll<HTMLElement>("*")) {
    for (const attribute of [...element.attributes]) if (attribute.name.startsWith("on")) element.removeAttribute(attribute.name);
  }
  for (const link of root.querySelectorAll("a[href]")) {
    const href = link.getAttribute("href") ?? "";
    if (!SAFE_URL.test(href)) link.removeAttribute("href");
    else if (!/^(https?:|mailto:|#|\/)/i.test(href)) link.setAttribute("href", resolve(href, false) ?? "#");
    if (/^https?:/i.test(href)) link.setAttribute("rel", "noopener noreferrer");
  }
  for (const image of root.querySelectorAll("img[src]")) {
    const src = image.getAttribute("src") ?? "";
    if (/^https?:/i.test(src)) continue;
    const resolved = SAFE_URL.test(src) ? resolve(src, true) : null;
    if (resolved) image.setAttribute("src", resolved);
    else image.remove();
  }
  return root;
}
