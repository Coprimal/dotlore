import type { TreeNode } from "@/lib/tree";

/** One row the tree shows, in display order. */
export type TreeRow = {
  path: string;
  kind: TreeNode["kind"];
  depth: number;
  parent: string | null;
  /** A folder with children: it has a chevron and `aria-expanded`. */
  expandable: boolean;
  open: boolean;
};

export type TreeKeyAction = { kind: "focus" | "toggle"; path: string } | null;

/** Rows under open folders only, as `TreeNode` renders them. */
export function visibleTreeRows(
  nodes: TreeNode[],
  isOpen: (path: string, depth: number) => boolean,
  depth = 0,
  parent: string | null = null,
): TreeRow[] {
  const rows: TreeRow[] = [];
  for (const node of nodes) {
    const expandable = node.kind === "folder" && node.children.length > 0;
    const open = expandable && isOpen(node.path, depth);
    rows.push({ path: node.path, kind: node.kind, depth, parent, expandable, open });
    if (open) rows.push(...visibleTreeRows(node.children, isOpen, depth + 1, node.path));
  }
  return rows;
}

/**
 * WAI-ARIA tree keys: ↑/↓ move between visible rows; → opens a closed folder
 * or moves into an open one; ← closes an open folder or moves to the parent.
 * `canToggle: false` (a filter keeps every folder open) makes ← go to the parent.
 */
export function nextTreeFocus(
  rows: TreeRow[],
  current: string,
  key: string,
  { canToggle = true }: { canToggle?: boolean } = {},
): TreeKeyAction {
  const index = rows.findIndex((row) => row.path === current);
  const row = rows[index];
  if (!row) return null;
  const focus = (path: string | undefined): TreeKeyAction =>
    path === undefined ? null : { kind: "focus", path };
  switch (key) {
    case "ArrowDown":
      return focus(rows[index + 1]?.path);
    case "ArrowUp":
      return focus(rows[index - 1]?.path);
    case "ArrowRight":
      if (!row.expandable) return null;
      if (row.open) return focus(rows[index + 1]?.path);
      return canToggle ? { kind: "toggle", path: row.path } : null;
    case "ArrowLeft":
      if (row.expandable && row.open && canToggle) return { kind: "toggle", path: row.path };
      return focus(row.parent ?? undefined);
    default:
      return null;
  }
}

/**
 * The tab-stop path a row passes to `path`'s row: itself or a descendant, else
 * null. Only the rows on the old and new tab stop's branch see a changed prop,
 * so the memoized `TreeNode` skips every other row on a key press.
 */
export function tabPathWithin(tabPath: string | null | undefined, path: string): string | null {
  if (!tabPath) return null;
  return tabPath === path || tabPath.startsWith(`${path}/`) ? tabPath : null;
}
