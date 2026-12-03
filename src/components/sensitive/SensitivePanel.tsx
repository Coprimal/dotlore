import { Info, Loader2 } from "lucide-react";
import { useCallback, useEffect, useState, type ReactNode } from "react";

import { FileViewer } from "@/components/main/FileViewer";
import { requestUnlock } from "@/components/security/UnlockDialog";
import { useEncryptionStatus } from "@/components/settings/EncryptionSettings";
import { UntrackEntryDialog } from "@/components/tree/EntryPickerDialog";
import { untrackTarget } from "@/components/tree/entries";
import { Button } from "@/components/ui/button";
import { ScrollArea } from "@/components/ui/scroll-area";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { errorMessage, friendlyError } from "@/lib/errors";
import { listEntries, reportError } from "@/lib/ipc";
import { useRoots } from "@/lib/roots";
import type { EntryView } from "@/lib/types";

import {
  loadSensitiveFiles,
  sensitiveReloadKey,
  type SensitiveFailure,
  type SensitiveProject,
} from "./sensitive-files";
import { SensitiveTree, type SensitiveSelection } from "./SensitiveTree";

const NOTICE = "Files that match your sensitive patterns, in every project.";
const UNLOCK_APPLY = "Unlock & apply";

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

/** [indent depth, bar width]: a project row, then its files, like `SensitiveTree`. */
const SKELETON_ROWS: Array<[number, string]> = [
  [0, "45%"],
  [1, "60%"],
  [1, "52%"],
  [0, "38%"],
  [1, "66%"],
];

/** The loaded two-column body, as placeholders. Its spinner fades in after ~150 ms. */
function SensitiveSkeleton() {
  return (
    <div
      role="status"
      aria-busy="true"
      aria-label="Loading sensitive files"
      className="flex min-h-0 flex-1"
    >
      <div className="flex w-96 shrink-0 flex-col gap-0.5 border-r border-border p-2">
        {SKELETON_ROWS.map(([depth, width], index) => (
          <div
            key={index}
            className="flex h-8 items-center pr-2"
            style={{ paddingLeft: `calc(10px + ${depth + 1} * (1rem + 0.375rem))` }}
          >
            <div
              aria-hidden
              className="h-3.5 rounded-2xl bg-muted motion-safe:animate-pulse"
              style={{ width }}
            />
          </div>
        ))}
      </div>
      <Centered>
        {/* Two elements: `animate-spin` and `appear-delayed` both set `animation`. */}
        <span aria-hidden className="inline-flex appear-delayed">
          <Loader2 className="size-4 animate-spin text-muted-foreground" />
        </span>
      </Centered>
    </div>
  );
}

function LoadError({ message, onRetry }: { message: string; onRetry: () => void }) {
  const { title, detail } = friendlyError(message);
  return (
    <Centered>
      <div role="alert" className="flex flex-col items-center gap-3 text-center">
        <div className="flex flex-col gap-1">
          <p className="text-foreground">Could not list sensitive files.</p>
          <p className="text-sm text-muted-foreground">{title}</p>
          {detail !== title && (
            <p className="max-w-full font-path text-xs break-words whitespace-pre-wrap text-muted-foreground select-text">
              {detail}
            </p>
          )}
        </div>
        <RetryButton onRetry={onRetry} />
      </div>
    </Centered>
  );
}

function RetryButton({ disabled, onRetry }: { disabled?: boolean; onRetry: () => void }) {
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="shrink-0"
            aria-label="Retry"
            disabled={disabled}
            onClick={onRetry}
          />
        }
      >
        Retry
      </TooltipTrigger>
      <TooltipContent>Retry</TooltipContent>
    </Tooltip>
  );
}

/** One line per project whose files failed to load, so none is dropped silently. */
function FailedProjects({
  failed,
  retrying,
  onRetry,
}: {
  failed: SensitiveFailure[];
  retrying: boolean;
  onRetry: () => void;
}) {
  return (
    <div role="alert" className="flex items-start gap-3">
      <ul className="flex max-h-40 min-w-0 flex-1 flex-col gap-2 overflow-y-auto">
        {failed.map((project) => {
          const { title, detail } = friendlyError(project.error);
          return (
            <li key={project.slug} className="flex min-w-0 flex-col gap-0.5">
              <p className="text-sm text-foreground">
                Could not read {project.displayName}: {title}
              </p>
              {detail !== title && (
                <p className="max-w-full font-path text-xs break-words whitespace-pre-wrap text-muted-foreground select-text">
                  {detail}
                </p>
              )}
            </li>
          );
        })}
      </ul>
      <RetryButton disabled={retrying} onRetry={onRetry} />
    </div>
  );
}

export function SensitivePanel() {
  const { locked, roots } = useRoots();
  const reloadKey = sensitiveReloadKey(roots);
  const [status] = useEncryptionStatus();
  const unlocked = status?.unlocked === true;
  const [projects, setProjects] = useState<SensitiveProject[] | null>(null);
  /** Each listed project's include entries, for Untrack. */
  const [entries, setEntries] = useState<Record<string, EntryView[]>>({});
  const [selection, setSelection] = useState<SensitiveSelection | null>(null);
  const [untrack, setUntrack] = useState<{ slug: string; entry: EntryView } | null>(null);
  /** Shown only while nothing has loaded; a later failure keeps the last list. */
  const [loadError, setLoadError] = useState<string | null>(null);
  /** Projects whose files failed to load in the last load. */
  const [failed, setFailed] = useState<SensitiveFailure[]>([]);
  /** A load is in flight: the per-project Retry is disabled at once. */
  const [reloading, setReloading] = useState(false);

  // Clears the error before its first await, so a Retry shows the skeleton at once.
  const reload = useCallback(async () => {
    setLoadError(null);
    setReloading(true);
    try {
      const { projects: list, failed: failures } = await loadSensitiveFiles();
      const lists = await Promise.all(
        list.map((project) => listEntries(project.slug).catch((): EntryView[] => [])),
      );
      setProjects(list);
      setFailed(failures);
      setEntries(Object.fromEntries(list.map((project, i) => [project.slug, lists[i]])));
      setSelection((current) => (exists(list, current) ? current : null));
    } catch (cause) {
      const message = errorMessage(cause, "Could not list sensitive files");
      reportError(message);
      setLoadError(message);
    } finally {
      setReloading(false);
    }
  }, []);

  // A root whose rev moved, or an unlock, can change tracked files; `reload` keeps a
  // selection that still exists.
  useEffect(() => {
    void reload();
  }, [reload, reloadKey, unlocked]);

  function targetOf(slug: string, rel: string): EntryView | null {
    return untrackTarget(rel, "file", entries[slug] ?? []);
  }

  const empty = projects !== null && projects.length === 0;
  const failedLines = (
    <FailedProjects failed={failed} retrying={reloading} onRetry={() => void reload()} />
  );
  const anyHeld =
    projects?.some((project) => project.files.some((file) => file.state === "Held")) ?? false;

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
        {anyHeld && !unlocked ? (
          <Tooltip>
            <TooltipTrigger
              render={
                <Button
                  type="button"
                  size="sm"
                  className="shrink-0"
                  aria-label={UNLOCK_APPLY}
                  onClick={requestUnlock}
                />
              }
            >
              {UNLOCK_APPLY}
            </TooltipTrigger>
            <TooltipContent>{UNLOCK_APPLY}</TooltipContent>
          </Tooltip>
        ) : null}
      </header>
      {projects === null ? (
        loadError !== null ? (
          <LoadError message={loadError} onRetry={() => void reload()} />
        ) : (
          <SensitiveSkeleton />
        )
      ) : empty && failed.length > 0 ? (
        // Nothing found because a project failed is not "No sensitive files".
        <Centered>
          <div className="w-full max-w-xl">{failedLines}</div>
        </Centered>
      ) : empty ? (
        <Centered>
          <div className="flex flex-col gap-1 text-center">
            <p className="text-foreground">No sensitive files</p>
            <p className="text-sm text-muted-foreground">
              A tracked file appears here when it matches one of your sensitive patterns.
            </p>
          </div>
        </Centered>
      ) : (
        <div className="flex min-h-0 flex-1 flex-col">
          {failed.length > 0 ? (
            <div className="shrink-0 border-b border-border px-6 py-3">{failedLines}</div>
          ) : null}
          <div className="flex min-h-0 flex-1">
            <div className="flex w-96 shrink-0 flex-col border-r border-border">
              <ScrollArea horizontal className="min-h-0 flex-1">
                <div className="w-max min-w-full p-2">
                  <SensitiveTree
                    projects={projects}
                    encrypted={status?.enabled === true}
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
