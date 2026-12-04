import { errorMessage } from "@/lib/errors";
import { listRoots, trackedFiles } from "@/lib/ipc";
import { compareAlpha, compareRoots } from "@/lib/order";
import { buildTree, type TreeNode } from "@/lib/tree";
import type { TrackedFile } from "@/lib/types";

/** One project's tracked files and their byte total. */
export type BiggestProject = {
  slug: string;
  displayName: string;
  root: string;
  bytes: number;
  files: TrackedFile[];
  /** `files` as a folder tree, every level largest first. */
  tree: TreeNode[];
};

/** A project whose tracked files failed to load, with the raw error. */
export type BiggestFailure = {
  slug: string;
  displayName: string;
  error: string;
};

/** Rows shown per level; the rest is one "N smaller items" line. */
export const BIGGEST_LIMIT = 50;

/**
 * Every linked project with tracked files, largest first, and the projects
 * whose files failed to load (never dropped silently).
 */
export async function loadBiggest(): Promise<{
  projects: BiggestProject[];
  failed: BiggestFailure[];
}> {
  const roots = (await listRoots()).filter((row) => row.linked);
  const results = await Promise.allSettled(roots.map((row) => trackedFiles(row.slug)));
  const projects: BiggestProject[] = [];
  const failed: BiggestFailure[] = [];
  roots.forEach((row, i) => {
    const result = results[i];
    if (result.status === "rejected") {
      const error = errorMessage(result.reason, "Could not list tracked files");
      failed.push({ slug: row.slug, displayName: row.name, error });
      return;
    }
    if (result.value.length === 0) return;
    const bytes = result.value.reduce((sum, f) => sum + f.bytes, 0);
    projects.push({
      slug: row.slug,
      displayName: row.name,
      root: row.path,
      bytes,
      files: result.value,
      tree: sizeTree(result.value),
    });
  });
  projects.sort(
    (a, b) =>
      b.bytes - a.bytes ||
      compareRoots({ name: a.displayName, slug: a.slug }, { name: b.displayName, slug: b.slug }),
  );
  return { projects, failed };
}

function bySize(nodes: TreeNode[]): TreeNode[] {
  return nodes
    .map((node) => ({ ...node, children: bySize(node.children) }))
    .sort((a, b) => b.bytes - a.bytes || compareAlpha(a.name, b.name));
}

/** The folder/file tree of `files`, every level largest first. */
export function sizeTree(files: TrackedFile[]): TreeNode[] {
  return bySize(buildTree(files));
}

/** The first `limit` nodes, and how many (and how many bytes) are left out. */
export function capNodes(
  nodes: TreeNode[],
  limit: number,
): { shown: TreeNode[]; hidden: number; hiddenBytes: number } {
  const rest = nodes.slice(limit);
  return {
    shown: nodes.slice(0, limit),
    hidden: rest.length,
    hiddenBytes: rest.reduce((sum, node) => sum + node.bytes, 0),
  };
}
