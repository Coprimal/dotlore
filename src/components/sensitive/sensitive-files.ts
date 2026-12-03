import { errorMessage } from "@/lib/errors";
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

/** A project whose tracked files failed to load, with the raw error. */
export type SensitiveFailure = {
  slug: string;
  displayName: string;
  error: string;
};

/**
 * Every project's Secret files, sorted by project name then path, and the
 * projects whose files failed to load (never dropped silently).
 */
export async function loadSensitiveFiles(): Promise<{
  projects: SensitiveProject[];
  failed: SensitiveFailure[];
}> {
  const roots = [...(await listRoots())].sort(compareRoots);
  const results = await Promise.allSettled(roots.map((row) => trackedFiles(row.slug)));
  const projects: SensitiveProject[] = [];
  const failed: SensitiveFailure[] = [];
  roots.forEach((row, i) => {
    const result = results[i];
    if (result.status === "rejected") {
      const error = errorMessage(result.reason, "Could not list tracked files");
      failed.push({ slug: row.slug, displayName: row.name, error });
      return;
    }
    const files = result.value
      .filter((f) => f.sensitivity === "secret")
      .sort((a, b) => compareAlpha(a.rel, b.rel));
    if (files.length === 0) return;
    projects.push({ slug: row.slug, displayName: row.name, root: row.path, files });
  });
  return { projects, failed };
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
