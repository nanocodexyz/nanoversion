import { File, FileDiff } from "@pierre/diffs";

const THEME = { dark: "pierre-dark", light: "pierre-light" };
const UNSAFE_CSS = ":host{--diffs-font-size:12.5px}";

export function renderFile(container: HTMLElement, name: string, contents: string): () => void {
  const file = new File({ theme: THEME, themeType: "system", overflow: "scroll", disableFileHeader: true, unsafeCSS: UNSAFE_CSS });
  file.render({ file: { name, contents }, containerWrapper: container });
  return () => file.cleanUp();
}

export function renderDiff(container: HTMLElement, name: string, before: string | null, after: string | null, split: boolean): () => void {
  const diff = new FileDiff({ theme: THEME, themeType: "system", diffStyle: split ? "split" : "unified", overflow: "scroll", lineDiffType: "word", unsafeCSS: UNSAFE_CSS });
  const oldFile = before === null ? null : { name, contents: before };
  const newFile = after === null ? null : { name, contents: after };
  if (oldFile === null && newFile === null) return () => {};
  if (oldFile === null) diff.render({ oldFile: null, newFile: newFile!, containerWrapper: container });
  else if (newFile === null) diff.render({ oldFile, newFile: null, containerWrapper: container });
  else diff.render({ oldFile, newFile, containerWrapper: container });
  return () => diff.cleanUp();
}
