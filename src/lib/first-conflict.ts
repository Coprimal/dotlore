import { uniqueConflictRels } from "./conflicts";
import type { ConflictView } from "./types";

export type FirstConflictSteps = {
  /** Same frame as the click: select the root and show the resolver placeholder. */
  begin: (slug: string) => void;
  fetch: (slug: string) => Promise<ConflictView[]>;
  open: (slug: string, rel: string) => void;
  /** No conflict, or the fetch failed: the root view. */
  fallback: (slug: string) => void;
};

/**
 * "Open the first conflict" with the click reacting first. A fetch that lands
 * after a newer `start` or a `cancel` (the user clicked elsewhere) does nothing.
 */
export function firstConflictOpener(steps: FirstConflictSteps) {
  let generation = 0;
  return {
    start(slug: string): Promise<void> {
      const token = ++generation;
      steps.begin(slug);
      return steps
        .fetch(slug)
        .catch((): ConflictView[] => [])
        .then((views) => {
          if (token !== generation) return;
          const first = uniqueConflictRels(views)[0];
          if (first) steps.open(slug, first);
          else steps.fallback(slug);
        });
    },
    cancel(): void {
      generation += 1;
    },
  };
}
