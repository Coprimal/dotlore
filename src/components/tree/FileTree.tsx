import {
  useCallback,
  useDeferredValue,
  useEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
  type SyntheticEvent,
} from "react";

import { Check, ChevronDown, KeyRound, Loader2, Plus, RefreshCw } from "lucide-react";

import { TreeSkeleton } from "@/components/layout/AppSkeleton";
import { RootOverflowMenu, StarRootButton } from "@/components/layout/RootActions";
import { SearchBar } from "@/components/sidebar/SearchBar";
import {
  EntryPickerDialog,
  UntrackEntryDialog,
} from "@/components/tree/EntryPickerDialog";
import { formatBytes } from "@/components/tree/entries";
import {
  QuickResolveDialog,
  type QuickResolveTarget,
} from "@/components/tree/QuickResolveDialog";
import {
  canUnmarkSensitive,
  markedPatternListed,
  sensitivePatternFor,
  undoMarkPatterns,
  withoutSensitivePattern,
  withSensitivePattern,
} from "@/components/tree/sensitive-pattern";
import { TreeNode, weightClass, type TreeKeepScope } from "@/components/tree/TreeNode";
import {
  nextTreeFocus,
  tabPathWithin,
  visibleTreeRows,
  type TreeRow,
} from "@/components/tree/tree-keys";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { toast } from "@/components/ui/toast";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import {
  conflictLiveRel,
  keepAllFiles,
  uniqueConflictRels,
  viewsInScope,
  type KeepAllChoice,
} from "@/lib/conflicts";
import { errorMessage, friendlyError } from "@/lib/errors";
import {
  conflicts as fetchConflicts,
  listEntries,
  maxFileMb,
  sensitiveMatch,
  sensitivePatterns,
  setSensitivePatterns,
  syncNow,
  trackedFiles,
} from "@/lib/ipc";
import { useRoots, useSyncing, useTaskLabel } from "@/lib/roots";
import {
  buildTree,
  bytesWeight,
  filterTree,
  filterTreeBySize,
  SIZE_BANDS,
  type SizeBand,
} from "@/lib/tree";
import type { ConflictView, EntryView, RootRow, Sensitivity, TrackedFile } from "@/lib/types";
import { cn } from "@/lib/utils";
import { thisComputer } from "@/lib/os";

const DEFAULT_MAX_FILE_BYTES = 50 * 1024 * 1024;
const EMPTY_CONFLICTS = new Set<string>();
const EMPTY_CONFLICT_VIEWS = new Map<string, ConflictView[]>();

type TreeData = {
  files: TrackedFile[];
  listed: EntryView[];
  conflicts: Set<string>;
  conflictViews: Map<string, ConflictView[]>;
  maxFileBytes: number;
  /** Raw text of a failed `trackedFiles` / `listEntries`; the lists are then not known. */
  error: string | null;
};

type TreeSnapshot = TreeData & {
  slug: string | null;
  linked: boolean;
};

function emptyTreeData(error: string | null = null): TreeData {
  return {
    files: [],
    listed: [],
    conflicts: new Set<string>(),
    conflictViews: new Map<string, ConflictView[]>(),
    maxFileBytes: DEFAULT_MAX_FILE_BYTES,
    error,
  };
}

function markedToastId(pattern: string): string {
  return `dotlore-marked-${pattern}`;
}

function sameLines(a: readonly string[], b: readonly string[]): boolean {
  return a.length === b.length && a.every((line, index) => line === b[index]);
}

/**
 * One linked project's tree. A failed file or entry list is an error, not an
 * empty project: an empty list would read as "nothing tracked". Conflicts and
 * the size limit keep their fallbacks.
 */
export async function loadTreeData(slug: string): Promise<TreeData> {
  try {
    const [listedFiles, views, listed, maxMb] = await Promise.all([
      trackedFiles(slug),
      fetchConflicts(slug).catch((): ConflictView[] => []),
      listEntries(slug),
      maxFileMb().catch(() => 50),
    ]);
    return {
      files: listedFiles,
      listed,
      conflicts: conflictPathSet(views),
      conflictViews: conflictViewMap(views),
      maxFileBytes: maxMb * 1024 * 1024,
      error: null,
    };
  } catch (cause) {
    return emptyTreeData(errorMessage(cause, "Could not load this project's files"));
  }
}

/** FileTree stays mounted across sidebar selection — drop the previous project. */
export function treeDialogsAfterRootChange(): {
  pickerOpen: false;
  untrackTarget: null;
  files: TrackedFile[];
  listed: EntryView[];
} {
  return { pickerOpen: false, untrackTarget: null, files: [], listed: [] };
}

export function treeLoadMatches(
  current: { slug: string | null; linked: boolean },
  started: { slug: string | null; linked: boolean },
): boolean {
  return current.slug === started.slug && current.linked === started.linked;
}

/** Linked trees fetch before they can paint. Anything already shown for another
 * project must not stay on screen while that fetch runs. */
export function treeAwaitingLoad(
  current: { slug: string | null; linked: boolean },
  shown: { slug: string | null; linked: boolean } | null,
): boolean {
  if (!current.linked || current.slug === null) return false;
  if (shown === null) return true;
  return shown.slug !== current.slug || shown.linked !== current.linked;
}

/** A linked root that tracks nothing would otherwise show a blank tree. Never on a failed load. */
export function showEmptyTreeHint(
  root: RootRow,
  fileCount: number,
  filtering: boolean,
  error: string | null,
): boolean {
  return root.linked && error === null && fileCount === 0 && !filtering;
}

function conflictPathSet(views: ConflictView[]): Set<string> {
  return new Set(views.map((view) => String(view.live).replace(/\\/g, "/")));
}

function conflictViewMap(views: ConflictView[]): Map<string, ConflictView[]> {
  const map = new Map<string, ConflictView[]>();
  for (const view of views) {
    const rel = conflictLiveRel(view);
    map.set(rel, [...(map.get(rel) ?? []), view]);
  }
  return map;
}

/**
 * The footer line. An unlinked root never loads a file list, so counting its
 * files would read as "this project is empty" rather than "nothing is being
 * tracked here yet".
 */
export function projectFileCountLabel(count: number): string {
  return `${count} ${count === 1 ? "file" : "files"}`;
}

/** The footer count. A failed load has no count, so it must not read "0 files". */
export function treeFooterCount(files: TrackedFile[], error: string | null): string {
  return error === null ? projectFileCountLabel(files.length) : "Files not loaded";
}

export function projectSizeLabel(files: TrackedFile[], linked: boolean): string {
  if (!linked) return "Not linked";
  return `${projectFileCountLabel(files.length)} · ${formatBytes(totalBytes(files))}`;
}

export function totalBytes(files: TrackedFile[]): number {
  return files.reduce((sum, file) => sum + file.bytes, 0);
}

/** Empty-tree copy. A size filter has its own line; mixed filters share "No matches". */
export function treeEmptyMessage(
  querying: boolean,
  sensitiveOnly: boolean,
  sizeFiltered: boolean,
): string {
  if (sizeFiltered && !querying && !sensitiveOnly) return "No files in this size";
  if (!querying && sensitiveOnly && !sizeFiltered) return "No sensitive files";
  return "No matches";
}

export function fileSensitivityMap(files: TrackedFile[]): Map<string, Sensitivity | null> {
  return new Map(files.map((file) => [file.rel, file.sensitivity]));
}

function SizeBandMenu({
  value,
  disabled,
  onChange,
}: {
  value: SizeBand | null;
  disabled: boolean;
  onChange: (next: SizeBand | null) => void;
}) {
  const current = SIZE_BANDS.find((band) => band.id === value);
  return (
    <DropdownMenu>
      <DropdownMenuTrigger
        render={
          <Button
            type="button"
            variant="ghost"
            size="xs"
            disabled={disabled}
            aria-label="Filter by size"
            className={cn(
              "shrink-0 px-1.5 font-normal tabular-nums",
              current ? "text-foreground" : "text-muted-foreground",
            )}
          />
        }
      >
        {current ? current.label : "Size"}
        <ChevronDown aria-hidden />
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" side="top" sideOffset={6} className="min-w-36">
        {SIZE_BANDS.map((band) => (
          <DropdownMenuItem
            key={band.id}
            className="py-1.5 text-xs"
            onClick={() => onChange(value === band.id ? null : band.id)}
          >
            <span className="flex-1">{band.label}</span>
            {value === band.id ? <Check aria-hidden className="size-3.5" /> : null}
          </DropdownMenuItem>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

/** Shown instead of the tree when its file or entry list failed to load. */
export function TreeLoadError({ message, onRetry }: { message: string; onRetry: () => void }) {
  const { title, detail } = friendlyError(message);
  return (
    <div role="alert" className="flex items-center gap-2 px-2 py-1.5 text-sm">
      <div className="flex min-w-0 flex-1 flex-col gap-1">
        <p className="text-muted-foreground">{title}</p>
        {detail !== title && (
          <p className="font-path text-xs break-words whitespace-pre-wrap text-muted-foreground select-text">
            {detail}
          </p>
        )}
      </div>
      <Tooltip>
        <TooltipTrigger
          render={
            <Button
              type="button"
              variant="outline"
              size="xs"
              className="shrink-0"
              aria-label="Retry"
              onClick={onRetry}
            />
          }
        >
          Retry
        </TooltipTrigger>
        <TooltipContent>Retry</TooltipContent>
      </Tooltip>
    </div>
  );
}

function TreeSeeding({ name }: { name: string }) {
  return (
    <div
      className="flex h-full min-h-0 min-w-0 flex-col"
      aria-busy="true"
      aria-live="polite"
    >
      <header className="flex h-row min-w-0 shrink-0 items-center border-b border-border px-3">
        <span className="min-w-0 flex-1 truncate text-foreground" title={name}>
          {name}
        </span>
      </header>
      <div className="flex min-h-0 flex-1 flex-col items-center justify-center gap-3 px-6 text-muted-foreground">
        <Loader2 className="size-5 animate-spin" aria-hidden />
        <p className="text-center text-sm">Adding files…</p>
      </div>
    </div>
  );
}

function allConflictViews(byRel: ReadonlyMap<string, ConflictView[]>): ConflictView[] {
  const all: ConflictView[] = [];
  for (const group of byRel.values()) all.push(...group);
  return all;
}

/** Conflict views for one tree path, from the full map rather than visible children. */
export function scopedViews(
  byRel: ReadonlyMap<string, ConflictView[]>,
  path: string,
  kind: "file" | "folder",
): ConflictView[] {
  return viewsInScope(allConflictViews(byRel), { kind, path });
}

/** One array per path, so a recursive tree does not filter the map again. */
export function memoizedScopedViews(
  byRel: ReadonlyMap<string, ConflictView[]>,
): (path: string, kind: "file" | "folder") => ConflictView[] {
  const all = allConflictViews(byRel);
  const cache = new Map<string, ConflictView[]>();
  return (path, kind) => {
    const key = `${kind}\0${path}`;
    const hit = cache.get(key);
    if (hit) return hit;
    const views = viewsInScope(all, { kind, path });
    cache.set(key, views);
    return views;
  };
}

/** Confirm target for a file or a folder. `device` is the menu item's word. */
export function quickTargetForScope(
  byRel: ReadonlyMap<string, ConflictView[]>,
  scope: TreeKeepScope,
  choice: KeepAllChoice,
  device?: string,
): QuickResolveTarget | null {
  const scoped = scopedViews(byRel, scope.path, scope.kind);
  const kept = keepAllFiles(scoped, scope, choice);
  if (kept.length === 0) return null;
  return {
    choice,
    ...(device ? { device } : {}),
    scopeCount: uniqueConflictRels(scoped).length,
    files: kept.map((file) => ({
      ...file,
      views: scoped.filter((view) => conflictLiveRel(view) === file.rel),
    })),
  };
}

/** The row Tab lands on: the focused row, else the selected file, else the first row. */
function treeTabPath(
  rows: TreeRow[],
  focusedPath: string | null,
  selectedRel: string | null,
): string | null {
  for (const path of [focusedPath, selectedRel]) {
    if (path !== null && rows.some((row) => row.path === path)) return path;
  }
  return rows[0]?.path ?? null;
}

const TREE_KEYS = new Set(["ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight"]);

/** The `TreeNode` row an event came from; null for a portaled menu or dialog. */
function eventTreeRow(event: SyntheticEvent<HTMLElement>): HTMLElement | null {
  if (!(event.target instanceof Element)) return null;
  const row = event.target.closest<HTMLElement>("[data-tree-path]");
  return row && event.currentTarget.contains(row) ? row : null;
}

export function quickResolveIsDisabled(
  locked: boolean,
  resolvingRel: string | null,
  hasQuickTarget: boolean,
): boolean {
  return locked || resolvingRel !== null || hasQuickTarget;
}

export function FileTree() {
  const {
    roots,
    selectedSlug,
    selectedRel,
    selectFile,
    openResolver,
    busy,
    seeding,
    locked,
    resolvingRel,
    showHistory,
  } = useRoots();
  const syncing = useSyncing();
  const taskLabel = useTaskLabel();
  const tracking = taskLabel !== null;
  const root = roots.find((row) => row.slug === selectedSlug) ?? null;
  const seedingItem = seeding.find((item) => item.slug === selectedSlug) ?? null;

  const [snapshot, setSnapshot] = useState<TreeSnapshot | null>(null);
  const [openBySlug, setOpenBySlug] = useState<Record<string, Record<string, boolean>>>(
    {},
  );
  const [pickerOpen, setPickerOpen] = useState(false);
  const [untrackTarget, setUntrackTarget] = useState<EntryView | null>(null);
  const [quickTarget, setQuickTarget] = useState<QuickResolveTarget | null>(null);
  const [query, setQuery] = useState("");
  const [sensitiveOnly, setSensitiveOnly] = useState(false);
  const [sizeBand, setSizeBand] = useState<SizeBand | null>(null);
  const [focusedPath, setFocusedPath] = useState<string | null>(null);
  const loadId = useRef({ slug: selectedSlug, linked: !!root?.linked });

  const statusKey = root ? JSON.stringify(root.status) : "";

  const loadTree = useCallback(async (): Promise<TreeData> => {
    if (seedingItem || !selectedSlug || !root?.linked) return emptyTreeData();
    return loadTreeData(selectedSlug);
  }, [selectedSlug, root?.linked, seedingItem]);

  const commitTree = useCallback(
    (started: { slug: string | null; linked: boolean }, next: TreeData) => {
      if (!treeLoadMatches(loadId.current, started)) return;
      setSnapshot({ ...next, slug: started.slug, linked: started.linked });
    },
    [],
  );

  const refetch = useCallback(() => {
    const started = { slug: selectedSlug, linked: !!root?.linked };
    void loadTree().then((next) => {
      commitTree(started, next);
    });
  }, [loadTree, commitTree, selectedSlug, root?.linked]);

  // Drop the failed snapshot first: the skeleton shows in this render, and the
  // load runs behind it.
  const retry = useCallback(() => {
    setSnapshot(null);
    refetch();
  }, [refetch]);

  // The global sensitive list, for the Unmark item.
  const [customPatterns, setCustomPatterns] = useState<string[]>([]);
  const keepPatterns = useCallback((next: string[]) => {
    setCustomPatterns((current) => (sameLines(current, next) ? current : next));
  }, []);
  // A toast's Undo runs after later renders, and a row's menu check must stay
  // a stable prop: they read these through refs.
  const lockedRef = useRef(locked);
  lockedRef.current = locked;
  const refetchRef = useRef(refetch);
  refetchRef.current = refetch;
  const customPatternsRef = useRef(customPatterns);
  customPatternsRef.current = customPatterns;
  const slugRef = useRef(selectedSlug);
  slugRef.current = selectedSlug;

  /** Write `next`, then show it: the list, the tree, and no stale Mark toast for `pattern`. */
  const writePatterns = useCallback(
    async (next: string[], pattern: string) => {
      await setSensitivePatterns(next);
      toast.close(markedToastId(pattern));
      keepPatterns(next);
      refetchRef.current();
    },
    [keepPatterns],
  );

  // Asked when a candidate row's menu opens: the builtin floor is the
  // backend's, so the tree never copies its matcher.
  const checkUnmark = useCallback(async (rel: string): Promise<boolean> => {
    const slug = slugRef.current;
    if (slug === null) return false;
    const match = await sensitiveMatch(slug, rel, true);
    return canUnmarkSensitive(rel, customPatternsRef.current, match);
  }, []);

  const unmarkSensitive = useCallback(
    (rel: string) => {
      if (lockedRef.current) return;
      const slug = slugRef.current;
      void (async () => {
        const pattern = sensitivePatternFor(rel);
        const current = await sensitivePatterns();
        const next = withoutSensitivePattern(current, pattern);
        if (next === current) return;
        await writePatterns(next, pattern);
        if (slug === null) return;
        const match = await sensitiveMatch(slug, rel);
        if (match.builtin || match.custom) {
          toast.add({
            title: "Still sensitive: another pattern in Settings → Sensitive matches this file.",
            type: "warning",
            timeout: 8000,
          });
        }
      })().catch(() => {
        // a setter failure is reported by setSensitivePatterns; a getter failure leaves the list unchanged
      });
    },
    [writePatterns],
  );

  const markSensitive = useCallback(
    (rel: string) => {
      void (async () => {
        const pattern = sensitivePatternFor(rel);
        const current = await sensitivePatterns();
        const next = withSensitivePattern(current, pattern);
        if (next === current) return;
        await setSensitivePatterns(next);
        keepPatterns(next);
        refetchRef.current();
        // Only this action appended `pattern`, so only its toast offers Undo.
        const id = markedToastId(pattern);
        toast.add({
          id,
          title: `Marked as sensitive: ${pattern}`,
          description:
            "This pattern applies to every project. Earlier versions stay in cloud history until you wipe cloud data.",
          type: "success",
          timeout: 8000,
          actionProps: {
            children: "Undo",
            onClick: () => {
              toast.close(id);
              if (lockedRef.current) {
                toast.add({
                  title: "Unlock Dotlore to undo",
                  description: `${pattern} stays sensitive. Unlock, then use "Unmark as sensitive".`,
                  type: "warning",
                  timeout: 8000,
                });
                return;
              }
              void (async () => {
                // Only while the list is still exactly what Mark wrote: any
                // edit since (a line added in Settings) leaves the list alone.
                const undone = undoMarkPatterns(await sensitivePatterns(), next, pattern);
                if (undone === null) {
                  toast.add({
                    title: "The sensitive list changed since; use Unmark as sensitive instead.",
                    type: "warning",
                    timeout: 8000,
                  });
                  return;
                }
                await writePatterns(undone, pattern);
              })().catch(() => {
                // a setter failure is reported by setSensitivePatterns; a getter failure leaves the list unchanged
              });
            },
          },
        });
      })().catch(() => {
        // a setter failure is reported by setSensitivePatterns; a getter failure leaves the list unchanged
      });
    },
    [keepPatterns, writePatterns],
  );

  useEffect(() => {
    loadId.current = { slug: selectedSlug, linked: !!root?.linked };
    const next = treeDialogsAfterRootChange();
    setPickerOpen(next.pickerOpen);
    setUntrackTarget(next.untrackTarget);
    setQuickTarget(null);
    setQuery("");
    setSensitiveOnly(false);
    setSizeBand(null);
  }, [selectedSlug, root?.linked]);

  useEffect(() => {
    if (seedingItem) return;
    const started = { slug: selectedSlug, linked: !!root?.linked };
    void (async () => {
      const next = await loadTree();
      commitTree(started, next);
    })();
    // `root?.rev`: a cycle can change files while the status stays Synced.
  }, [loadTree, commitTree, statusKey, root?.rev, selectedSlug, root?.linked, seedingItem]);

  // Another device or Settings can change the global list: re-read it when the
  // root's `rev` moves (it hashes the sensitive patterns), not on every status push.
  useEffect(() => {
    void (async () => keepPatterns(await sensitivePatterns()))().catch(() => {
      // getter failed; keep the last list
    });
  }, [keepPatterns, root?.rev, selectedSlug]);

  const currentTree = { slug: selectedSlug, linked: !!root?.linked };
  const treeReady =
    snapshot !== null &&
    snapshot.slug === currentTree.slug &&
    snapshot.linked === currentTree.linked;
  const awaiting = !seedingItem && treeAwaitingLoad(currentTree, snapshot);
  const files = treeReady && snapshot ? snapshot.files : [];
  const trackedBytes = totalBytes(files);
  const entries = treeReady && snapshot ? snapshot.listed : [];
  const conflictSet = treeReady && snapshot ? snapshot.conflicts : EMPTY_CONFLICTS;
  const conflictViewsByRel =
    treeReady && snapshot ? snapshot.conflictViews : EMPTY_CONFLICT_VIEWS;
  const maxFileBytes = treeReady && snapshot ? snapshot.maxFileBytes : DEFAULT_MAX_FILE_BYTES;
  const loadError = treeReady && snapshot ? snapshot.error : null;

  const tree = useMemo(() => (awaiting ? [] : buildTree(files)), [awaiting, files]);
  const sensitivityByRel = useMemo(() => fileSensitivityMap(files), [files]);
  // Candidates only, with no IPC: a row asks the backend when its menu opens.
  const unmarkableRels = useMemo(
    () =>
      new Set(
        files
          .filter(
            (file) =>
              file.sensitivity === "secret" && markedPatternListed(file.rel, customPatterns),
          )
          .map((file) => file.rel),
      ),
    [files, customPatterns],
  );
  const hasSecret = useMemo(
    () => files.some((file) => file.sensitivity === "secret"),
    [files],
  );
  const showSensitiveOnly = sensitiveOnly && hasSecret;
  // The field shows each key at once; the tree filters behind it. Everything
  // that shapes the tree reads the deferred query, so the urgent render does
  // not open every folder of the unfiltered tree.
  const deferredQuery = useDeferredValue(query);
  const querying = deferredQuery.trim().length > 0;
  const filtering = querying || showSensitiveOnly || sizeBand !== null;
  const visibleTree = useMemo(() => {
    const matched = filterTree(
      tree,
      deferredQuery,
      showSensitiveOnly ? (rel) => sensitivityByRel.get(rel) === "secret" : undefined,
    );
    return sizeBand ? filterTreeBySize(matched, sizeBand) : matched;
  }, [tree, deferredQuery, showSensitiveOnly, sensitivityByRel, sizeBand]);

  useEffect(() => {
    if (!hasSecret) setSensitiveOnly(false);
  }, [hasSecret]);

  const isOpen = useCallback(
    (path: string, depth: number): boolean => {
      // Search, size, and the sensitive toggle keep every remaining folder open.
      if (filtering) return true;
      if (!selectedSlug) return false;
      const explicit = openBySlug[selectedSlug]?.[path];
      if (explicit !== undefined) return explicit;
      return depth === 0;
    },
    [filtering, openBySlug, selectedSlug],
  );

  const onToggle = useCallback(
    (path: string, depth: number) => {
      if (!selectedSlug || filtering) return;
      const next = !isOpen(path, depth);
      setOpenBySlug((current) => ({
        ...current,
        [selectedSlug]: { ...current[selectedSlug], [path]: next },
      }));
    },
    [filtering, isOpen, selectedSlug],
  );

  const scopedViewsForNode = useMemo(
    () => memoizedScopedViews(conflictViewsByRel),
    [conflictViewsByRel],
  );

  // The backend holds one resolution snapshot. A keep-all would replace the
  // open resolver's snapshot, and a second confirm must wait for the first.
  const quickResolveDisabled = quickResolveIsDisabled(
    locked,
    resolvingRel,
    quickTarget !== null,
  );

  const onQuickResolve = useCallback(
    (scope: TreeKeepScope, choice: KeepAllChoice, device?: string) => {
      const target = quickTargetForScope(conflictViewsByRel, scope, choice, device);
      if (target) setQuickTarget(target);
    },
    [conflictViewsByRel],
  );

  // Stable, so a memoized `TreeNode` skips a render that changed nothing.
  const onSelectNode = useCallback(
    (path: string) => {
      if (conflictSet.has(path) && selectedSlug) {
        openResolver(selectedSlug, path);
      } else {
        selectFile(path);
      }
    },
    [conflictSet, selectedSlug, openResolver, selectFile],
  );

  const onHistory = useCallback(
    (rel: string) => {
      if (selectedSlug) showHistory(selectedSlug, rel);
    },
    [selectedSlug, showHistory],
  );

  // Roving tabindex: keys move focus only; Enter (or a click) selects.
  const rows = useMemo(() => visibleTreeRows(visibleTree, isOpen), [visibleTree, isOpen]);
  const tabPath = treeTabPath(rows, focusedPath, selectedRel);

  const onTreeFocus = (event: SyntheticEvent<HTMLDivElement>) => {
    const row = eventTreeRow(event);
    if (row) setFocusedPath(row.dataset.treePath ?? null);
  };

  const onTreeKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.metaKey || event.ctrlKey || event.altKey) return;
    const element = eventTreeRow(event);
    const row = rows.find((item) => item.path === element?.dataset.treePath);
    if (!element || !row) return;
    if (event.key === "Enter") {
      // A focused inner button already acts on Enter itself.
      if (event.target !== element) return;
      event.preventDefault();
      if (row.expandable) onToggle(row.path, row.depth);
      else if (row.kind === "file") onSelectNode(row.path);
      return;
    }
    if (!TREE_KEYS.has(event.key)) return;
    event.preventDefault();
    const action = nextTreeFocus(rows, row.path, event.key, { canToggle: !filtering });
    if (action?.kind === "toggle") {
      onToggle(row.path, row.depth);
    } else if (action?.kind === "focus") {
      event.currentTarget
        .querySelector<HTMLElement>(`[data-tree-path="${CSS.escape(action.path)}"]`)
        ?.focus();
    }
  };

  if (seedingItem) {
    return <TreeSeeding name={seedingItem.name} />;
  }

  if (!root) {
    return <div className="h-full" />;
  }

  if (awaiting) {
    return <TreeSkeleton title={root.name} />;
  }

  return (
    <div className="flex h-full min-h-0 min-w-0 flex-col">
      <header
        data-tour="project-header"
        className="flex h-row min-w-0 shrink-0 items-center gap-2 border-b border-border px-3"
      >
        <span className="min-w-0 flex-1 truncate text-foreground" title={root.name}>
          {root.name}
        </span>
        <div className="flex shrink-0 items-center gap-0.5">
          <StarRootButton />
          <Tooltip>
            <TooltipTrigger
              render={
                <Button
                  variant="ghost"
                  size="icon-xs"
                  className="text-muted-foreground"
                  disabled={busy || syncing || !root.linked}
                  aria-busy={syncing || undefined}
                  aria-label="Sync now"
                  onClick={() => {
                    void syncNow().catch(() => {
                      // Banner is set by `run()`.
                    });
                  }}
                />
              }
            >
              <RefreshCw
                aria-hidden
                className={cn(syncing && "animate-spin")}
              />
            </TooltipTrigger>
            <TooltipContent>Sync now</TooltipContent>
          </Tooltip>
          <Tooltip>
            <TooltipTrigger render={<span className="inline-flex" />}>
              <Button
                variant="ghost"
                size="icon-xs"
                className="text-muted-foreground"
                disabled={busy || tracking || !root.linked}
                aria-label="Add to track"
                onClick={() => setPickerOpen(true)}
              >
                <Plus aria-hidden />
              </Button>
            </TooltipTrigger>
            <TooltipContent>
              {tracking ? "A process is running" : "Add to track"}
            </TooltipContent>
          </Tooltip>
          <RootOverflowMenu />
        </div>
      </header>
      <div className="flex shrink-0 items-center gap-1 border-b border-border px-3 py-2">
        <SearchBar
          value={query}
          onChange={setQuery}
          placeholder="Search files"
          label="Search files and folders"
          onKeyDown={(event) => {
            if (event.key === "Escape" && query) {
              event.preventDefault();
              setQuery("");
            }
          }}
        />
      </div>
      <div
        data-tour="file-tree"
        className="panel-scroll min-h-0 min-w-0 flex-1 overflow-auto"
      >
        <div className="flex flex-col gap-0.5 px-1.5 py-1">
        {filtering && loadError === null && visibleTree.length === 0 ? (
          <p className="px-2 py-1.5 text-sm text-muted-foreground">
            {treeEmptyMessage(querying, showSensitiveOnly, sizeBand !== null)}
          </p>
        ) : null}
        {!root.linked ? (
          <p className="px-2 py-1.5 text-sm text-muted-foreground">
            {`This folder is in your cloud but not linked on ${thisComputer()}. Use the link button on its sidebar row to pick a local folder.`}
          </p>
        ) : null}
        {loadError !== null ? (
          <TreeLoadError message={loadError} onRetry={retry} />
        ) : null}
        {showEmptyTreeHint(root, files.length, filtering, loadError) ? (
          <p className="px-2 py-1.5 text-sm text-muted-foreground">
            Nothing tracked yet — use + to add
          </p>
        ) : null}
        {visibleTree.length > 0 ? (
          <div
            role="tree"
            aria-label="Files"
            className="flex flex-col gap-0.5"
            onFocus={onTreeFocus}
            onKeyDown={onTreeKeyDown}
          >
            {visibleTree.map((node) => (
              <TreeNode
                key={node.path}
                node={node}
                depth={0}
                selectedRel={selectedRel}
                conflictSet={conflictSet}
                isOpen={isOpen}
                onToggle={onToggle}
                onSelect={onSelectNode}
                entries={entries}
                onUntrack={setUntrackTarget}
                onMarkSensitive={markSensitive}
                onUnmarkSensitive={unmarkSensitive}
                unmarkableRels={unmarkableRels}
                checkUnmark={checkUnmark}
                markSensitiveDisabled={locked}
                onHistory={onHistory}
                rootPath={root.path}
                maxFileBytes={maxFileBytes}
                sensitivityByRel={sensitivityByRel}
                scopedViews={scopedViewsForNode}
                onQuickResolve={onQuickResolve}
                quickResolveDisabled={quickResolveDisabled}
                tabPath={tabPathWithin(tabPath, node.path)}
              />
            ))}
          </div>
        ) : null}
        </div>
      </div>
      <footer className="flex h-8 min-w-0 shrink-0 items-center gap-2 border-t border-border px-3 text-xs tabular-nums text-muted-foreground">
        <span className="min-w-0 flex-1 truncate">
          {root.linked && loadError !== null ? (
            treeFooterCount(files, loadError)
          ) : root.linked ? (
            <>
              {projectFileCountLabel(files.length)}
              {" · "}
              <span className={weightClass(bytesWeight(trackedBytes, maxFileBytes))}>
                {formatBytes(trackedBytes)}
              </span>
            </>
          ) : (
            projectSizeLabel(files, false)
          )}
        </span>
        <Tooltip>
          <TooltipTrigger render={<span className="inline-flex" />}>
            <Button
              variant="ghost"
              size="icon-xs"
              className={cn(
                showSensitiveOnly
                  ? "bg-muted text-foreground"
                  : "text-muted-foreground",
              )}
              disabled={!hasSecret}
              aria-label="Show only sensitive files"
              aria-pressed={showSensitiveOnly}
              onClick={() => setSensitiveOnly((current) => !current)}
            >
              <KeyRound aria-hidden />
            </Button>
          </TooltipTrigger>
          <TooltipContent>Show only sensitive files</TooltipContent>
        </Tooltip>
        <SizeBandMenu value={sizeBand} disabled={!root.linked} onChange={setSizeBand} />
      </footer>
      {root.linked ? (
        <>
          <EntryPickerDialog
            key={root.slug}
            slug={root.slug}
            entries={entries}
            files={files}
            open={pickerOpen}
            onOpenChange={setPickerOpen}
            onMutated={refetch}
          />
          <UntrackEntryDialog
            key={`untrack-${root.slug}`}
            slug={root.slug}
            entry={untrackTarget}
            entries={entries}
            open={untrackTarget !== null}
            onOpenChange={(next) => {
              if (!next) setUntrackTarget(null);
            }}
            onMutated={refetch}
          />
          <QuickResolveDialog
            key={`quick-${root.slug}`}
            slug={root.slug}
            target={quickTarget}
            open={quickTarget !== null}
            onOpenChange={(next) => {
              if (!next) setQuickTarget(null);
            }}
            onResolved={refetch}
          />
        </>
      ) : null}
    </div>
  );
}
