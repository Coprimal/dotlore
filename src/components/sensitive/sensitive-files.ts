import { listRoots, trackedFiles } from "@/lib/ipc";
import { compareAlpha, compareRoots } from "@/lib/order";
import type { RootRow, TrackedFile } from "@/lib/types";

/** One project's Secret files. */
export type SensitiveProject = {
  slug: string;
  displayName: string;
  root: string;
  files: TrackedFile[];
};

/**
 * Every project's Secret files, sorted by project name then path.
 * A project whose files fail to load is skipped.
 */
export async function loadSensitiveFiles(): Promise<SensitiveProject[]> {
  const roots = [...(await listRoots())].sort(compareRoots);
  const results = await Promise.allSettled(roots.map((row) => trackedFiles(row.slug)));
  const groups: SensitiveProject[] = [];
  roots.forEach((row, i) => {
    const result = results[i];
    if (result.status === "rejected") return;
    const files = result.value
      .filter((f) => f.sensitivity === "secret")
      .sort((a, b) => compareAlpha(a.rel, b.rel));
    if (files.length === 0) return;
    groups.push({ slug: row.slug, displayName: row.name, root: row.path, files });
  });
  return groups;
}

/**
 * What the Sensitive list depends on from the status pushes: the roots and each one's
 * change key. A cycle that changed nothing keeps the same key, so the list is not reloaded.
 */
export function sensitiveReloadKey(rows: RootRow[]): string {
  return rows
    .map((row) => `${row.slug}:${row.linked ? 1 : 0}:${row.rev ?? ""}`)
    .sort()
    .join("\n");
}
