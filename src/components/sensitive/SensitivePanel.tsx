import { Info } from "lucide-react";
import { useCallback, useEffect, useState, type ReactNode } from "react";

import { FileViewer } from "@/components/main/FileViewer";
import { UntrackEntryDialog } from "@/components/tree/EntryPickerDialog";
import { untrackTarget } from "@/components/tree/entries";
import { ScrollArea } from "@/components/ui/scroll-area";
import { errorMessage } from "@/lib/errors";
import { listEntries, reportError } from "@/lib/ipc";
import { useRoots } from "@/lib/roots";
import type { EntryView } from "@/lib/types";

import { loadSensitiveFiles, type SensitiveProject } from "./sensitive-files";
import { SensitiveTree, type SensitiveSelection } from "./SensitiveTree";

const NOTICE = "Files that match your sensitive patterns, in every project.";

function exists(projects: SensitiveProject[], selection: SensitiveSelection | null): boolean {
  return (
    selection !== null &&
    projects.some(
      (project) =>
        project.slug === selection.slug && project.files.some((file) => file.rel === selection.rel),
    )
  );
}

function Centered({ children }: { children: ReactNode }) {
  return (
    <div className="flex min-h-0 flex-1 items-center justify-center px-6">{children}</div>
  );
}

export function SensitivePanel() {
  const { locked, cycleGen } = useRoots();
  const [projects, setProjects] = useState<SensitiveProject[] | null>(null);
  /** Each listed project's include entries, for Untrack. */
  const [entries, setEntries] = useState<Record<string, EntryView[]>>({});
  const [selection, setSelection] = useState<SensitiveSelection | null>(null);
  const [untrack, setUntrack] = useState<{ slug: string; entry: EntryView } | null>(null);

  const reload = useCallback(async () => {
    try {
      const list = await loadSensitiveFiles();
      const lists = await Promise.all(
        list.map((project) => listEntries(project.slug).catch((): EntryView[] => [])),
      );
      setProjects(list);
      setEntries(Object.fromEntries(list.map((project, i) => [project.slug, lists[i]])));
      setSelection((current) => (exists(list, current) ? current : null));
    } catch (cause) {
      reportError(errorMessage(cause, "Could not list sensitive files"));
    }
  }, []);

  // A cycle can add or change tracked files; `reload` keeps a selection that still exists.
  useEffect(() => {
    void reload();
  }, [reload, cycleGen]);

  function targetOf(slug: string, rel: string): EntryView | null {
    return untrackTarget(rel, "file", entries[slug] ?? []);
  }

  const empty = projects !== null && projects.length === 0;

  return (
    <div className="flex h-full min-h-0 flex-col">
      <header className="flex shrink-0 items-start gap-4 border-b border-border px-6 py-4">
        <div className="flex min-w-0 flex-1 flex-col gap-2">
          <h1 className="font-heading text-base font-medium text-foreground">Sensitive</h1>
          <p className="flex items-center gap-2 text-sm text-foreground">
            <Info aria-hidden className="size-4 shrink-0 text-muted-foreground" />
            <span>{NOTICE}</span>
          </p>
        </div>
      </header>
      {projects === null ? null : empty ? (
        <Centered>
          <div className="flex flex-col gap-1 text-center">
            <p className="text-foreground">No sensitive files</p>
            <p className="text-sm text-muted-foreground">
              A tracked file appears here when it matches one of your sensitive patterns.
            </p>
          </div>
        </Centered>
      ) : (
        <div className="flex min-h-0 flex-1">
          <div className="flex w-72 shrink-0 flex-col border-r border-border">
            <ScrollArea horizontal className="min-h-0 flex-1">
              <div className="w-max min-w-full p-2">
                <SensitiveTree
                  projects={projects}
                  selection={selection}
                  onSelect={setSelection}
                  canUntrack={(slug, rel) => targetOf(slug, rel) !== null}
                  untrackDisabled={locked}
                  onUntrack={(slug, rel) => {
                    const entry = targetOf(slug, rel);
                    if (entry) setUntrack({ slug, entry });
                  }}
                />
              </div>
            </ScrollArea>
          </div>
          <div className="flex min-h-0 min-w-0 flex-1 flex-col">
            {selection ? (
              <FileViewer
                key={`${selection.slug}/${selection.rel}`}
                slug={selection.slug}
                rel={selection.rel}
              />
            ) : (
              <Centered>
                <p className="text-center text-muted-foreground">
                  Select a file to see it here.
                </p>
              </Centered>
            )}
          </div>
        </div>
      )}
      <UntrackEntryDialog
        slug={untrack?.slug ?? ""}
        entry={untrack?.entry ?? null}
        entries={untrack ? (entries[untrack.slug] ?? []) : []}
        open={untrack !== null}
        onOpenChange={(next) => {
          if (!next) setUntrack(null);
        }}
        onMutated={() => void reload()}
      />
    </div>
  );
}
