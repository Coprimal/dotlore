import { Component, useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import { DEMO_FILES, DEMO_ROOT, DEMO_ROOTS, isDemoMode, setDemoMode } from "@/lib/demo";
import { isLinux } from "@/lib/os";
import {
  emptyRootsState,
  RootsContext,
  type AppView,
  type RootsContextValue,
} from "@/lib/roots";

import { TourOverlay } from "./TourOverlay";
import type { TourStep } from "./tour-steps";

/** A made-up cloud folder, so the footer and the cloud folder button show their usual state. */
const DEMO_PROVIDER_DIR = isLinux ? "~/Dropbox" : "~/Library/Mobile Documents/com~apple~CloudDocs";

/** The file the tour opens. Never the Secret demo file. */
const DEMO_SELECTED_REL = "CLAUDE.md";

const noop = () => {};
const resolved = async () => {};

/**
 * End the tour: demo mode off first, then `refresh` (App's real
 * `refreshRoots`), so the refresh reaches the backend, not the demo table.
 */
export async function endTour({ refresh }: { refresh: () => Promise<void> }): Promise<void> {
  setDemoMode(false);
  await refresh();
}

type DemoNav = {
  view: AppView;
  selectedSlug: string | null;
  selectedRel: string | null;
};

/** The demo window's roots: the demo project selected, local navigation, writers that do nothing. */
function demoRoots(nav: DemoNav, setNav: (next: DemoNav) => void): RootsContextValue {
  const show = (view: AppView) => () => setNav({ ...nav, view });
  const select = (slug: string, rel: string | null) =>
    setNav({ view: "root", selectedSlug: slug, selectedRel: rel });
  return {
    ...emptyRootsState,
    roots: DEMO_ROOTS,
    providerDir: DEMO_PROVIDER_DIR,
    trackedBySlug: {
      [DEMO_ROOT.slug]: {
        files: DEMO_FILES.length,
        bytes: DEMO_FILES.reduce((sum, file) => sum + file.bytes, 0),
      },
    },
    view: nav.view,
    selectedSlug: nav.selectedSlug,
    selectedRel: nav.selectedRel,
    selectRoot: (slug) => select(slug, null),
    selectFile: (rel) => select(nav.selectedSlug ?? DEMO_ROOT.slug, rel),
    // The resolver would open a real resolution: select the file instead.
    openResolver: (slug, rel) => select(slug, rel),
    openFirstConflict: (slug) => select(slug, null),
    closeResolver: noop,
    setResolverDirty: noop,
    showAllProjects: show("all"),
    showStarred: show("starred"),
    showConflicts: show("conflicts"),
    showErrors: show("errors"),
    showTrash: show("trash"),
    showSensitive: show("sensitive"),
    showBiggest: show("biggest"),
    showHistory: noop,
    toggleStar: noop,
    applyProvider: noop,
    refreshRoots: resolved,
    addProject: resolved,
    inflight: 0,
    busy: false,
    locked: false,
    banner: null,
    commandErrors: [],
    setBanner: noop,
  };
}

/** Ends the tour when the demo window throws, instead of leaving it half drawn. */
class TourErrorBoundary extends Component<
  { onError: () => void; children: ReactNode },
  { failed: boolean }
> {
  state = { failed: false };

  static getDerivedStateFromError() {
    return { failed: true };
  }

  componentDidCatch() {
    this.props.onError();
  }

  render() {
    return this.state.failed ? null : this.props.children;
  }
}

type TourHostProps = {
  /** The full window (sidebar, tree, main column, footer), drawn with demo data. */
  children: ReactNode;
  /**
   * Called once when the tour ends (Finish, Skip tour, Esc or an error).
   * App unmounts this host, which turns demo mode off, then switches back to
   * its real roots and refreshes them.
   */
  onEnd: () => void;
  steps?: TourStep[];
};

/**
 * Draws `children` with the demo project instead of the user's projects,
 * plus the tour overlay. Demo mode is on before the children mount (they
 * fetch in their effects) and off again when this unmounts.
 */
export function TourHost({ children, onEnd, steps }: TourHostProps) {
  const [ready, setReady] = useState(isDemoMode);
  const [nav, setNav] = useState<DemoNav>({
    view: "root",
    selectedSlug: DEMO_ROOT.slug,
    selectedRel: DEMO_SELECTED_REL,
  });
  const ended = useRef(false);

  useEffect(() => {
    setDemoMode(true);
    setReady(true);
    return () => setDemoMode(false);
  }, []);

  // Demo mode stays on until this unmounts, so the demo window never draws
  // with the real backend reachable.
  const end = useCallback(() => {
    if (ended.current) return;
    ended.current = true;
    onEnd();
  }, [onEnd]);

  const value = useMemo(() => demoRoots(nav, setNav), [nav]);

  return (
    <RootsContext.Provider value={value}>
      <TourErrorBoundary onError={end}>
        {ready ? (
          // The window is a picture during the tour: no clicks, no focus.
          <div inert className="contents">
            {children}
          </div>
        ) : null}
        <TourOverlay onEnd={end} steps={steps} />
      </TourErrorBoundary>
    </RootsContext.Provider>
  );
}
