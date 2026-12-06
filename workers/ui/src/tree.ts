import { FileTree, type GitStatusEntry, themeToTreeStyles } from "@pierre/trees";
import pierreDark from "@pierre/theme/pierre-dark";
import pierreLight from "@pierre/theme/pierre-light";

export interface TreeOptions {
  paths: string[];
  selected?: string;
  expanded?: string[];
  onOpen(path: string): void;
  onExpand?(dir: string): void;
}

export interface TreeHandle {
  reset(paths: string[]): void;
  add(paths: string[]): void;
  status(entries: GitStatusEntry[]): void;
  select(path: string): void;
  destroy(): void;
}

const dark = matchMedia("(prefers-color-scheme: dark)");

function applyTheme(host: HTMLElement): void {
  const styles = themeToTreeStyles((dark.matches ? pierreDark : pierreLight) as Parameters<typeof themeToTreeStyles>[0]);
  for (const [name, value] of Object.entries(styles)) host.style.setProperty(name, value);
}

function ancestors(path: string): string[] {
  const parts = path.split("/").filter(Boolean);
  const out: string[] = [];
  for (let index = 1; index < parts.length; index++) out.push(parts.slice(0, index).join("/") + "/");
  if (path.endsWith("/")) out.push(path);
  return out;
}

export function mountTree(container: HTMLElement, options: TreeOptions): TreeHandle {
  let opening = false;
  let known = new Set(options.paths);
  const expandedSeen = new Set<string>();
  const tree = new FileTree({
    paths: options.paths,
    flattenEmptyDirectories: true,
    initialExpansion: options.paths.length <= 40 ? "open" : "closed",
    initialExpandedPaths: [...(options.expanded ?? []), ...(options.selected ? ancestors(options.selected) : [])],
    initialSelectedPaths: options.selected ? [options.selected] : [],
    search: options.paths.length > 30,
    density: "default",
    onSelectionChange: (paths) => {
      const path = paths[0];
      if (!opening && path && !path.endsWith("/")) options.onOpen(path);
    },
  } as ConstructorParameters<typeof FileTree>[0]);
  applyTheme(container);
  const themeListener = () => applyTheme(container);
  dark.addEventListener("change", themeListener);
  tree.render({ containerWrapper: container });
  const unsubscribe = options.onExpand
    ? tree.subscribe(() => {
        for (const path of known) {
          if (!path.endsWith("/") || expandedSeen.has(path)) continue;
          const item = tree.getItem(path);
          if (item && "isExpanded" in item && item.isExpanded()) {
            expandedSeen.add(path);
            options.onExpand?.(path);
          }
        }
      })
    : () => {};
  if (options.selected) requestAnimationFrame(() => tree.scrollToPath(options.selected!, { focus: false }));
  return {
    reset(paths) {
      known = new Set(paths);
      opening = true;
      const expanded = [...expandedSeen].filter((path) => known.has(path));
      tree.resetPaths(paths, { initialExpandedPaths: expanded });
      opening = false;
    },
    add(paths) {
      const fresh = paths.filter((path) => !known.has(path));
      for (const path of fresh) known.add(path);
      if (fresh.length > 0) tree.batch(fresh.map((path) => ({ type: "add", path }) as Parameters<typeof tree.batch>[0][number]));
    },
    status(entries) {
      tree.setGitStatus(entries.filter((entry) => known.has(entry.path)));
    },
    select(path) {
      opening = true;
      tree.getItem(path)?.select();
      opening = false;
    },
    destroy() {
      unsubscribe();
      dark.removeEventListener("change", themeListener);
      tree.cleanUp();
    },
  };
}
