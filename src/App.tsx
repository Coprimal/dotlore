import { Loader2 } from "lucide-react";
import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";

import { HistoryPanel } from "@/components/history/HistoryPanel";
import { AppBodyProvider } from "@/components/layout/app-body";
import {
  MainSkeleton,
  SidebarSkeleton,
  TreeSkeleton,
} from "@/components/layout/AppSkeleton";
import { Footer } from "@/components/layout/Footer";
import { Shell } from "@/components/layout/Shell";
import { AllProjects } from "@/components/main/AllProjects";
import { ConflictResolver } from "@/components/main/ConflictResolver";
import { DiscardChangesAlert } from "@/components/main/DiscardChangesAlert";
import { EmptyState } from "@/components/main/EmptyState";
import { ErrorsPanel } from "@/components/main/ErrorsPanel";
import { FileViewer } from "@/components/main/FileViewer";
import { NoticeToasts } from "@/components/notices/NoticeToasts";
import {
  Onboarding,
  shouldImportAgents,
} from "@/components/onboarding/Onboarding";
import { endTour, TourHost } from "@/components/onboarding/TourHost";
import { EncryptionUpgradePrompt } from "@/components/security/EncryptionUpgradePrompt";
import { UnlockDialog } from "@/components/security/UnlockDialog";
import { Sidebar } from "@/components/sidebar/Sidebar";
import { SensitivePanel } from "@/components/sensitive/SensitivePanel";
import { BiggestPanel } from "@/components/biggest/BiggestPanel";
import { ProviderSetup } from "@/components/setup/ProviderSetup";
import { TrashPanel } from "@/components/trash/TrashPanel";
import { TrackConfirmDialog } from "@/components/tree/EntryPickerDialog";
import { FileTree } from "@/components/tree/FileTree";
import { Toaster } from "@/components/ui/toast";
import { TooltipProvider } from "@/components/ui/tooltip";
import { useCloseGuard } from "@/lib/close-guard";
import { isDemoMode } from "@/lib/demo";
import { errorMessage } from "@/lib/errors";
import { firstConflictOpener } from "@/lib/first-conflict";
import {
  addRoot,
  BLOCKED,
  conflicts as fetchConflicts,
  gitMissing as fetchGitMissing,
  getWorkSnapshot,
  importInstalledAgents,
  listLinkable,
  listRoots,
  listenCycle,
  listenSettings,
  listenStatus,
  onboardingState,
  providerDir as fetchProviderDir,
  reportError,
  setBanner,
  subscribeWork,
  trackedStats,
} from "@/lib/ipc";
import { type LeaveTarget, shouldPromptLeave } from "@/lib/leave-guard";
import {
  applyCycle,
  applyDiscoveredHistory,
  applyRootDiscovery,
  applyShowHistory,
  emptyRootsState,
  emptyTrackedStats,
  folderName,
  overlayStatuses,
  revsToReload,
  RootsContext,
  rootsWithSeeding,
  useRoots,
  type CloudDiscovery,
  type LocalDiscovery,
  type RootsState,
  type SelectRootOptions,
  type TrackedStats,
} from "@/lib/roots";
import { SidebarQueryProvider } from "@/lib/sidebar-query";
import { readStarred, toggleStarred } from "@/lib/starred";
import {
  listenOpenView,
  takeOpenView,
  type OpenView,
  type RootRow,
} from "@/lib/types";

/** Import catalog agents when a provider is set. Failures show as a toast; refresh still runs. */
async function importAgentsWhenReady(dir: string | null): Promise<void> {
  if (dir === null) return;
  try {
    const report = await importInstalledAgents();
    if (report === BLOCKED) return;
    const first = report.failed[0];
    if (first) reportError(first.message);
  } catch {
    // `runTask` already stored the command error for the toast.
  }
}

function isLinked(roots: RootRow[], slug: string | null): boolean {
  if (!slug) return false;
  return roots.find((row) => row.slug === slug)?.linked === true;
}

/** Counts per slug; `null` when `trackedStats` failed. Never rejects. */
async function loadTrackedCounts(
  roots: RootRow[],
): Promise<Record<string, TrackedStats | null>> {
  const entries = await Promise.all(
    roots.map(async (row) => {
      if (!row.linked) return [row.slug, emptyTrackedStats] as const;
      try {
        return [row.slug, await trackedStats(row.slug)] as const;
      } catch {
        return [row.slug, null] as const;
      }
    }),
  );
  return Object.fromEntries(entries);
}

/** Dev-only marks: the conflict click, then the placeholder after it painted. */
const CONFLICT_CLICK_MARK = "dotlore:conflict-click";
const CONFLICT_PLACEHOLDER_MARK = "dotlore:conflict-placeholder";

/** Dev only: marks the frame after the placeholder painted and measures from the click. */
function PlaceholderPaintMark() {
  useEffect(() => {
    let timer = 0;
    const frame = requestAnimationFrame(() => {
      timer = window.setTimeout(() => {
        performance.mark(CONFLICT_PLACEHOLDER_MARK);
        try {
          performance.measure(
            "dotlore:conflict-click-to-placeholder",
            CONFLICT_CLICK_MARK,
            CONFLICT_PLACEHOLDER_MARK,
          );
        } catch {
          // No click mark: nothing to measure.
        }
      }, 0);
    });
    return () => {
      cancelAnimationFrame(frame);
      window.clearTimeout(timer);
    };
  }, []);
  return null;
}

/** The resolver's shape while its first conflict loads. Its spinner fades in after ~150 ms. */
function ResolverPlaceholder() {
  return (
    <div
      role="status"
      aria-busy="true"
      aria-label="Opening conflict"
      className="flex h-full min-h-0 flex-col"
    >
      {import.meta.env.DEV ? <PlaceholderPaintMark /> : null}
      <header className="flex h-row shrink-0 items-center gap-2 border-b border-border px-pad-x">
        <div
          aria-hidden
          className="h-3.5 w-48 rounded-2xl bg-muted motion-safe:animate-pulse"
        />
      </header>
      <div className="flex min-h-0 flex-1 items-center justify-center px-6">
        {/* Two elements: `animate-spin` and `appear-delayed` both set `animation`. */}
        <span aria-hidden className="inline-flex appear-delayed">
          <Loader2 className="size-4 animate-spin text-muted-foreground" />
        </span>
      </div>
    </div>
  );
}

/** `openingSlug`: the root whose first conflict is loading (App's; null in the tour). */
function MainPanel({ openingSlug = null }: { openingSlug?: string | null }) {
  const {
    view,
    historyTarget,
    selectedSlug,
    selectedRel,
    resolvingRel,
    closeResolver,
    selectRoot,
  } = useRoots();
  if (view === "all") return <AllProjects />;
  if (view === "starred") return <AllProjects starredOnly />;
  if (view === "conflicts") return <AllProjects conflictsOnly />;
  if (view === "errors") return <ErrorsPanel />;
  if (view === "trash") return <TrashPanel />;
  if (view === "sensitive") return <SensitivePanel />;
  if (view === "biggest") return <BiggestPanel />;
  if (view === "history" && historyTarget) {
    const { slug, rel, nonce } = historyTarget;
    return (
      <HistoryPanel
        key={`${slug}/${rel ?? ""}/${nonce}`}
        slug={slug}
        rel={rel}
        onBack={() => selectRoot(slug)}
      />
    );
  }
  // An open resolver stays until the conflicts arrive: unmounting it drops edits.
  if (openingSlug !== null && openingSlug === selectedSlug && resolvingRel === null) {
    return <ResolverPlaceholder />;
  }
  if (!selectedSlug || !selectedRel) return <EmptyState />;
  if (resolvingRel === selectedRel) {
    return (
      <ConflictResolver
        slug={selectedSlug}
        rel={selectedRel}
        onClose={closeResolver}
      />
    );
  }
  return (
    <FileViewer
      key={`${selectedSlug}/${selectedRel}`}
      slug={selectedSlug}
      rel={selectedRel}
    />
  );
}

function MainColumn({
  onboardingPending,
  importAgents,
  onOnboardingFinished,
  openingSlug,
}: {
  onboardingPending: boolean;
  importAgents: () => Promise<void>;
  onOnboardingFinished: () => void;
  openingSlug: string | null;
}) {
  const { providerDir } = useRoots();
  let main = <MainPanel openingSlug={openingSlug} />;
  if (onboardingPending) {
    main = (
      <Onboarding
        importAgents={importAgents}
        onFinished={onOnboardingFinished}
      />
    );
  } else if (providerDir === null) {
    main = <ProviderSetup />;
  }
  return <div className="h-full min-h-0 overflow-hidden">{main}</div>;
}

const noop = () => {};

/** The window `TourHost` draws: every column, whatever onboarding hides. */
function TourWindow() {
  const { view } = useRoots();
  return (
    <Shell
      hideTree={view !== "root"}
      sidebar={<Sidebar />}
      tree={<FileTree />}
      main={
        <div className="h-full min-h-0 overflow-hidden">
          <MainPanel />
        </div>
      }
      footer={<Footer />}
    />
  );
}

export function App() {
  const [state, setState] = useState<RootsState>(() => ({
    ...emptyRootsState,
    starredSlugs: readStarred(),
    loadingRoots: true,
  }));
  const [sidebarQuery, setSidebarQuery] = useState("");
  const [ready, setReady] = useState(false);
  /** Onboarding runs: the installed-agent import waits until it finishes. */
  const [onboardingPending, setOnboardingPending] = useState(false);
  const onboardingPendingRef = useRef(false);
  /** The guided tour shows the demo window instead of the user's projects. */
  const [tour, setTour] = useState(false);
  const tourRef = useRef(false);
  /** Bumped when a tour starts: a load begun before it is dropped. */
  const tourSeqRef = useRef(0);
  /**
   * The tour runs, or its demo mode is still on: a read would get demo
   * answers, so no load may write App's real roots state.
   */
  const inTour = useCallback(() => tourRef.current || isDemoMode(), []);
  const liveRef = useRef<RootRow[]>([]);
  const discoveryGen = useRef(0);
  const discoveryErrorRef = useRef<string | null>(null);
  const rootsRef = useRef(state.roots);
  rootsRef.current = state.roots;
  const stateRef = useRef(state);
  stateRef.current = state;
  const dirtyRef = useRef(false);
  /** The root whose first conflict is loading: the main panel shows the resolver placeholder. */
  const [openingSlug, setOpeningSlug] = useState<string | null>(null);
  const conflictOpenerRef = useRef<ReturnType<typeof firstConflictOpener> | null>(null);
  const [pendingLeave, setPendingLeave] = useState<{
    rel: string;
    run: () => void;
  } | null>(null);
  const leaveNameRef = useRef("");
  if (pendingLeave) {
    leaveNameRef.current = pendingLeave.rel.split("/").pop() ?? pendingLeave.rel;
  }
  const seedingSlugs = useRef(new Set<string>());
  const work = useSyncExternalStore(
    subscribeWork,
    getWorkSnapshot,
    getWorkSnapshot,
  );

  /** The rev each slug's counts were queued at; a failed load drops its entry. */
  const loadedAtRef = useRef<Record<string, string>>({});
  const pendingCounts = useRef(new Map<string, RootRow>());
  const countsTail = useRef<Promise<void>>(Promise.resolve());
  const countsNext = useRef<Promise<void> | null>(null);
  /**
   * Single-flight count loads: one batch runs at a time, and rows queued while
   * it runs join the one batch scheduled after it. Resolves when the batch
   * holding `rows` has merged.
   */
  const queueCounts = useCallback((rows: RootRow[]): Promise<void> => {
    if (inTour()) return Promise.resolve();
    for (const row of rows) pendingCounts.current.set(row.slug, row);
    if (countsNext.current) return countsNext.current;
    const next = countsTail.current.then(async () => {
      countsNext.current = null;
      const batch = [...pendingCounts.current.values()];
      pendingCounts.current.clear();
      // A tour met on the way: drop the batch (the refresh after the tour
      // reloads every root) and let a later status push reload these.
      const seq = tourSeqRef.current;
      const dropped = () => {
        if (!inTour() && seq === tourSeqRef.current) return false;
        for (const row of batch) delete loadedAtRef.current[row.slug];
        return true;
      };
      if (dropped()) return;
      const loaded = await loadTrackedCounts(batch);
      if (dropped()) return;
      for (const [slug, stats] of Object.entries(loaded)) {
        // Let the next status push retry a failed load.
        if (stats === null) delete loadedAtRef.current[slug];
      }
      setState((current) => {
        const known = new Set(current.roots.map((row) => row.slug));
        const merged: Record<string, TrackedStats> = {};
        for (const [slug, stats] of Object.entries(current.trackedBySlug)) {
          if (known.has(slug)) merged[slug] = stats;
        }
        for (const [slug, stats] of Object.entries(loaded)) {
          if (known.has(slug)) merged[slug] = stats ?? emptyTrackedStats;
        }
        return { ...current, trackedBySlug: merged };
      });
    });
    countsNext.current = next;
    countsTail.current = next;
    return next;
  }, [inTour]);

  // `forgetStatus` only on a fresh page and at the tour's end, where no status
  // push has been seen yet (see `listRoots`). Elsewhere `overlayStatuses`
  // keeps the last pushed statuses, and an added or removed root changes the
  // next payload anyway.
  const refreshCombined = useCallback(async (forgetStatus = false) => {
    // The refresh after the tour reloads everything.
    if (inTour()) return;
    const seq = tourSeqRef.current;
    const generation = ++discoveryGen.current;
    const [local, cloud] = await Promise.all([
      listRoots({ forgetStatus }).then(
        (rows): LocalDiscovery => ({ ok: true, rows }),
        (err): LocalDiscovery => ({
          ok: false,
          message: errorMessage(err, "Could not list configured projects"),
        }),
      ),
      listLinkable().then(
        (rows): CloudDiscovery => ({ ok: true, rows }),
        (err): CloudDiscovery => ({
          ok: false,
          message: errorMessage(err, "Could not list cloud projects"),
        }),
      ),
    ]);
    if (generation !== discoveryGen.current) return;
    if (inTour() || seq !== tourSeqRef.current) return;

    const applied = applyRootDiscovery({
      generation,
      latestGeneration: discoveryGen.current,
      local,
      cloud,
      previous: rootsRef.current,
    });
    if (!applied) return;
    const discovered = applied.roots;
    setState((current) => {
      if (generation !== discoveryGen.current) return current;
      if (inTour() || seq !== tourSeqRef.current) return current;
      // `listRoots` rows carry no rev: keep the last one seen per slug.
      const revs = new Map(current.roots.map((row) => [row.slug, row.rev]));
      // Nor notices: keep the last ones too, until a cycle reports again.
      const notices = new Map(
        current.roots.flatMap((row) => (row.notices ? [[row.slug, row.notices] as const] : [])),
      );
      const withRevs = discovered.map((row) => {
        if (!row.linked) return row;
        const kept = notices.get(row.slug);
        return { ...row, rev: row.rev ?? revs.get(row.slug), ...(kept ? { notices: kept } : {}) };
      });
      const selected = discovered.find(
        (row) => row.slug === current.selectedSlug,
      );
      const stillSelected = selected !== undefined;
      const seedingSelected = current.seeding.some(
        (item) => item.slug === current.selectedSlug,
      );
      const keepLive = selected?.linked === true;
      let error = current.error;
      if (applied.discoveryError !== null) {
        discoveryErrorRef.current = applied.discoveryError;
        error = applied.discoveryError;
      } else if (current.error === discoveryErrorRef.current) {
        error = null;
        discoveryErrorRef.current = null;
      } else {
        discoveryErrorRef.current = null;
      }
      return applyDiscoveredHistory(
        {
          ...current,
          roots: overlayStatuses(withRevs, liveRef.current),
          error,
          selectedSlug:
            stillSelected || seedingSelected ? current.selectedSlug : null,
          selectedRel: keepLive ? current.selectedRel : null,
          resolvingRel: keepLive ? current.resolvingRel : null,
        },
        discovered,
      );
    });
    await queueCounts(discovered);
  }, [inTour, queueCounts]);

  useEffect(() => {
    let cancelled = false;

    void (async () => {
      const [providerDir, gitMissing, onboarding] = await Promise.all([
        fetchProviderDir().catch((): null => null),
        fetchGitMissing().catch((): boolean => false),
        onboardingState().catch((): null => null),
      ]);
      if (cancelled) return;
      // Unknown: a Mac without a cloud folder is still onboarding; one with a
      // folder shows the window but skips the import this launch.
      const pending = onboarding?.pending ?? providerDir === null;
      onboardingPendingRef.current = pending;
      setOnboardingPending(pending);
      setState((current) => ({
        ...current,
        providerDir,
        gitMissing,
      }));
      if (onboarding !== null && shouldImportAgents(onboarding)) {
        await importAgentsWhenReady(providerDir);
      }
      if (cancelled) return;
      await refreshCombined(true);
      if (cancelled) return;
      setState((current) => ({ ...current, loadingRoots: false }));
      setReady(true);
    })();

    const unlisten = listenStatus((payload) => {
      liveRef.current = payload.roots;
      // Record the rev at queue time so a cycle landing mid-load is not lost.
      const changed = new Set(revsToReload(loadedAtRef.current, payload.roots));
      const reload = payload.roots.filter((row) => changed.has(row.slug));
      for (const row of reload) {
        if (row.rev) loadedAtRef.current[row.slug] = row.rev;
      }
      if (reload.length > 0) void queueCounts(reload);
      setState((current) => ({
        ...current,
        error: payload.error ?? discoveryErrorRef.current,
        roots: overlayStatuses(current.roots, payload.roots),
        appNotices: payload.notices ?? [],
      }));
    });

    // Counts reload from `listenStatus`, only for roots whose rev moved.
    const unlistenCycle = listenCycle((cycling) => {
      setState((current) => applyCycle(current, cycling));
    });

    // A peer's rename reaches unlinked rows only through discovery.
    const unlistenSettings = listenSettings(() => {
      void refreshCombined().catch(() => {});
    });

    return () => {
      cancelled = true;
      void unlisten.then((stop) => stop());
      void unlistenCycle.then((stop) => stop());
      void unlistenSettings.then((stop) => stop());
    };
  }, [refreshCombined, queueCounts]);

  const setResolverDirty = useCallback((dirty: boolean) => {
    dirtyRef.current = dirty;
  }, []);

  /**
   * Ask before a user action closes a resolver with unsaved Result changes.
   * Any navigation attempt drops a pending "open first conflict", even one
   * that stops at the prompt: a late fetch must not replace that prompt.
   */
  const guardLeave = useCallback(
    (run: () => void, target: LeaveTarget = { kind: "other" }) => {
      conflictOpenerRef.current?.cancel();
      setOpeningSlug(null);
      const go = () => {
        conflictOpenerRef.current?.cancel();
        setOpeningSlug(null);
        run();
      };
      const current = stateRef.current;
      const rel = current.resolvingRel;
      if (rel !== null && shouldPromptLeave(current, dirtyRef.current, target)) {
        setPendingLeave({ rel, run: go });
        return;
      }
      go();
    },
    [],
  );

  useCloseGuard(guardLeave);

  const selectRoot = useCallback((slug: string, options?: SelectRootOptions) => {
    const apply = () =>
      setState((current) => ({
        ...current,
        view: "root",
        selectedSlug: slug,
        selectedRel: current.selectedSlug === slug ? current.selectedRel : null,
        resolvingRel: current.selectedSlug === slug ? current.resolvingRel : null,
        focusRequest: options?.focusSidebar
          ? { slug, seq: (current.focusRequest?.seq ?? 0) + 1 }
          : current.focusRequest,
      }));
    guardLeave(apply, { kind: "selectRoot", slug });
  }, [guardLeave]);

  const selectFile = useCallback((rel: string) => {
    guardLeave(() =>
      setState((current) => {
        if (!isLinked(current.roots, current.selectedSlug)) return current;
        return {
          ...current,
          selectedRel: rel,
          resolvingRel: null,
        };
      }),
    );
  }, [guardLeave]);

  const openResolver = useCallback((slug: string, rel: string) => {
    const apply = () =>
      setState((current) => {
        if (!isLinked(current.roots, slug)) return current;
        return {
          ...current,
          view: "root",
          selectedSlug: slug,
          selectedRel: rel,
          resolvingRel: rel,
        };
      });
    guardLeave(apply, { kind: "openResolver", slug, rel });
  }, [guardLeave]);

  // `begin` sets state directly: going through `guardLeave` would cancel the
  // fetch it starts. `open` and `fallback` run only if no navigation was
  // attempted since; the cancel their own `guardLeave` call makes comes after.
  const conflictOpener = useMemo(
    () =>
      firstConflictOpener({
        begin: (slug) => {
          setState((current) => ({
            ...current,
            view: "root",
            selectedSlug: slug,
            selectedRel: current.selectedSlug === slug ? current.selectedRel : null,
            resolvingRel: current.selectedSlug === slug ? current.resolvingRel : null,
          }));
          setOpeningSlug(slug);
        },
        fetch: fetchConflicts,
        open: (slug, rel) => {
          setOpeningSlug(null);
          openResolver(slug, rel);
        },
        fallback: (slug) => {
          setOpeningSlug(null);
          selectRoot(slug);
        },
      }),
    [openResolver, selectRoot],
  );
  conflictOpenerRef.current = conflictOpener;

  /** Select the root and show the resolver placeholder at once, then open the first conflict. */
  const openFirstConflict = useCallback((slug: string) => {
    if (import.meta.env.DEV) performance.mark(CONFLICT_CLICK_MARK);
    if (!isLinked(rootsRef.current, slug)) {
      selectRoot(slug);
      return;
    }
    guardLeave(() => void conflictOpener.start(slug), { kind: "selectRoot", slug });
  }, [conflictOpener, guardLeave, selectRoot]);

  const closeResolver = useCallback(() => {
    guardLeave(() =>
      setState((current) => ({
        ...current,
        resolvingRel: null,
      })),
    );
  }, [guardLeave]);

  const showAllProjects = useCallback(() => {
    guardLeave(() =>
      setState((current) => ({
        ...current,
        view: "all",
        resolvingRel: null,
      })),
    );
  }, [guardLeave]);

  const showStarred = useCallback(() => {
    guardLeave(() =>
      setState((current) => ({
        ...current,
        view: "starred",
        resolvingRel: null,
      })),
    );
  }, [guardLeave]);

  const showConflicts = useCallback(() => {
    guardLeave(() =>
      setState((current) => ({
        ...current,
        view: "conflicts",
        resolvingRel: null,
      })),
    );
  }, [guardLeave]);

  const showErrors = useCallback(() => {
    guardLeave(() =>
      setState((current) => ({
        ...current,
        view: "errors",
        resolvingRel: null,
      })),
    );
  }, [guardLeave]);

  // The tray's "N conflicts…" and "Sync stopped in N projects…" rows. A
  // window the tray built takes the view once, after its roots loaded.
  const openTrayView = useCallback((view: OpenView) => {
    if (view.kind === "errors") showErrors();
    else openFirstConflict(view.slug);
  }, [openFirstConflict, showErrors]);

  useEffect(() => {
    if (!ready) return;
    void takeOpenView()
      .then((view) => {
        if (view) openTrayView(view);
      })
      .catch(() => {});
    const unlisten = listenOpenView(openTrayView);
    return () => {
      void unlisten.then((stop) => stop());
    };
  }, [ready, openTrayView]);

  const showTrash = useCallback(() => {
    guardLeave(() =>
      setState((current) => ({
        ...current,
        view: "trash",
        resolvingRel: null,
      })),
    );
  }, [guardLeave]);

  const showSensitive = useCallback(() => {
    guardLeave(() =>
      setState((current) => ({
        ...current,
        view: "sensitive",
        resolvingRel: null,
      })),
    );
  }, [guardLeave]);

  const showBiggest = useCallback(() => {
    guardLeave(() =>
      setState((current) => ({
        ...current,
        view: "biggest",
        resolvingRel: null,
      })),
    );
  }, [guardLeave]);

  const showHistory = useCallback((slug: string, rel: string | null = null) => {
    guardLeave(() => setState((current) => applyShowHistory(current, slug, rel)));
  }, [guardLeave]);

  const toggleStar = useCallback((slug: string) => {
    const starredSlugs = toggleStarred(slug);
    setState((current) => ({ ...current, starredSlugs }));
  }, []);

  const addProject = useCallback(
    async (path: string, slug: string) => {
      const name = folderName(path, slug);
      if (seedingSlugs.current.has(slug)) return;
      seedingSlugs.current.add(slug);
      setState((current) => ({
        ...current,
        seeding: current.seeding.some((item) => item.slug === slug)
          ? current.seeding
          : [...current.seeding, { slug, path, name }],
      }));
      try {
        const created = await addRoot(path, slug);
        await refreshCombined();
        const isHere = (selected: string | null) =>
          selected === slug || selected === created;
        if (isHere(stateRef.current.selectedSlug)) {
          guardLeave(() =>
            setState((current) => {
              if (!isHere(current.selectedSlug)) return current;
              return {
                ...current,
                view: "root",
                selectedSlug: created,
                selectedRel: null,
                resolvingRel: null,
              };
            }),
          );
        }
      } catch (err) {
        reportError(errorMessage(err, "Could not add project"));
        setState((current) => {
          if (current.selectedSlug !== slug) return current;
          return {
            ...current,
            selectedSlug: null,
            selectedRel: null,
            resolvingRel: null,
          };
        });
      } finally {
        seedingSlugs.current.delete(slug);
        setState((current) => ({
          ...current,
          seeding: current.seeding.filter((item) => item.slug !== slug),
        }));
      }
    },
    [guardLeave, refreshCombined],
  );

  const applyProvider = useCallback((dir: string) => {
    discoveryErrorRef.current = null;
    setState((current) => ({
      ...current,
      providerDir: dir,
      error: null,
      loadingRoots: true,
    }));
    void (async () => {
      const providerDir = await fetchProviderDir().catch(
        (): string | null => dir,
      );
      const resolved = providerDir ?? dir;
      setState((current) => ({
        ...current,
        providerDir: resolved,
      }));
      if (shouldImportAgents({ pending: onboardingPendingRef.current })) {
        await importAgentsWhenReady(resolved);
      }
      await refreshCombined();
      setState((current) => ({ ...current, loadingRoots: false }));
    })();
  }, [refreshCombined]);

  const refreshRoots = useCallback(() => refreshCombined(), [refreshCombined]);

  /**
   * Onboarding's import, once its encryption step is answered; the window
   * then opens on the imported projects. Never rejects (`runFinish`).
   */
  const importAgentsAfterOnboarding = useCallback(async () => {
    await importAgentsWhenReady(stateRef.current.providerDir);
    await refreshCombined().catch(() => {});
  }, [refreshCombined]);

  const finishOnboardingFlow = useCallback(() => {
    onboardingPendingRef.current = false;
    setOnboardingPending(false);
  }, []);

  /**
   * Onboarding's tour step and Settings' replay. Not while a listing or a
   * project add runs (demo mode would answer their reads); an open resolver
   * is closed the normal way first. False when refused.
   */
  const startTour = useCallback((): boolean => {
    const canStart = () =>
      !tourRef.current &&
      !stateRef.current.loadingRoots &&
      seedingSlugs.current.size === 0;
    if (!canStart()) return false;
    guardLeave(() => {
      if (!canStart()) return;
      tourRef.current = true;
      tourSeqRef.current += 1;
      setState((current) => ({ ...current, resolvingRel: null }));
      setTour(true);
    });
    return true;
  }, [guardLeave]);

  /** Finish, Skip tour, Esc or an error: `TourHost` unmounts, then the effect below runs. */
  const finishTour = useCallback(() => {
    setTour(false);
  }, []);

  // After the tour: `TourHost`'s unmount has turned demo mode off. Events
  // were dropped meanwhile, so forget what the last ones said, then reload.
  const tourShown = useRef(false);
  useEffect(() => {
    if (tour) {
      tourShown.current = true;
      return;
    }
    if (!tourShown.current) return;
    tourShown.current = false;
    liveRef.current = [];
    setState((current) =>
      current.cycling ? applyCycle(current, false) : current,
    );
    tourRef.current = false;
    void endTour({ refresh: () => refreshCombined(true) }).catch(() => {});
  }, [tour, refreshCombined]);

  const value = useMemo(
    () => ({
      ...state,
      roots: rootsWithSeeding(state.roots, state.seeding),
      selectRoot,
      selectFile,
      openResolver,
      openFirstConflict,
      closeResolver,
      setResolverDirty,
      showAllProjects,
      showStarred,
      showConflicts,
      showErrors,
      showTrash,
      showSensitive,
      showBiggest,
      showHistory,
      toggleStar,
      applyProvider,
      refreshRoots,
      addProject,
      startTour,
      inflight: work.inflight,
      busy: work.inflight > 0,
      locked: work.inflight > 0 || work.taskLabel !== null,
      banner: work.banner,
      commandErrors: work.errors,
      setBanner,
    }),
    [
      state,
      selectRoot,
      selectFile,
      openResolver,
      openFirstConflict,
      closeResolver,
      setResolverDirty,
      showAllProjects,
      showStarred,
      showConflicts,
      showErrors,
      showTrash,
      showSensitive,
      showBiggest,
      showHistory,
      toggleStar,
      applyProvider,
      refreshRoots,
      addProject,
      startTour,
      work,
    ],
  );

  const onboarding =
    ready && (onboardingPending || state.providerDir === null);

  return (
    <TooltipProvider delay={400}>
      <AppBodyProvider>
        <SidebarQueryProvider query={sidebarQuery} setQuery={setSidebarQuery}>
          <RootsContext.Provider value={value}>
            <TrackConfirmDialog />
            <UnlockDialog />
            <EncryptionUpgradePrompt />
            <DiscardChangesAlert
              open={pendingLeave !== null}
              fileName={leaveNameRef.current}
              onCancel={() => setPendingLeave(null)}
              onDiscard={() => {
                if (!pendingLeave) return;
                dirtyRef.current = false;
                const run = pendingLeave.run;
                setPendingLeave(null);
                run();
              }}
            />
            <Toaster>
              <NoticeToasts banner={work.banner} gitMissing={state.gitMissing} />
              {tour ? (
                // The full window, with the demo project, under the tour.
                <SidebarQueryProvider query="" setQuery={noop}>
                  <TourHost onEnd={finishTour}>
                    <TourWindow />
                  </TourHost>
                </SidebarQueryProvider>
              ) : (
                <Shell
                  hideTree={ready && (onboarding || state.view !== "root")}
                  sidebar={!ready ? <SidebarSkeleton /> : onboarding ? null : <Sidebar />}
                  tree={!ready ? <TreeSkeleton /> : <FileTree />}
                  main={
                    !ready ? (
                      <MainSkeleton />
                    ) : (
                      <MainColumn
                        onboardingPending={onboardingPending}
                        importAgents={importAgentsAfterOnboarding}
                        onOnboardingFinished={finishOnboardingFlow}
                        openingSlug={openingSlug}
                      />
                    )
                  }
                  footer={<Footer />}
                />
              )}
            </Toaster>
          </RootsContext.Provider>
        </SidebarQueryProvider>
      </AppBodyProvider>
    </TooltipProvider>
  );
}
