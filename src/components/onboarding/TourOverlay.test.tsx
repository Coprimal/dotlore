import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));

import { TooltipProvider } from "@/components/ui/tooltip";
import { DEMO_ROOT, isDemoMode, setDemoMode } from "@/lib/demo";
import {
  emptyRootsState,
  RootsContext,
  useRoots,
  type RootsContextValue,
} from "@/lib/roots";

import { endTour, TourHost } from "./TourHost";
import { tourKey } from "./TourOverlay";

// Shapes assumed for task 8.3 (README Verify policy: no DOM, SSR only):
// - `./TourOverlay` exports the pure reducer
//   `tourKey(state: { index: number; count: number }, key: string)`:
//   ArrowRight / ArrowLeft move one step, clamped to `0 .. count - 1` (the
//   key never finishes; the Finish button does); Escape returns `"end"`; any
//   other key returns the state unchanged.
// - `./TourHost` exports `TourHost({ children, onEnd })`: it renders its
//   children inside a demo `RootsContextValue` built from `@/lib/demo` (demo
//   roots, the demo project selected, no-op writers) plus the `TourOverlay`.
//   Its markup must render under `renderToStaticMarkup` (no portal before
//   mount). Extra props must be optional.
// - `./TourHost` exports `endTour({ refresh })`: turns demo mode off first,
//   then calls `refresh` (App's real `refreshRoots`), so the refresh reaches
//   the backend, not the demo table.

afterEach(() => {
  setDemoMode(false);
});

describe("tourKey", () => {
  it("moves with the arrows, clamped at both ends, and ends on Escape", () => {
    const at = (index: number) => ({ index, count: 3 });
    expect(tourKey(at(0), "ArrowRight")).toEqual(at(1));
    expect(tourKey(at(2), "ArrowRight")).toEqual(at(2));
    expect(tourKey(at(1), "ArrowLeft")).toEqual(at(0));
    expect(tourKey(at(0), "ArrowLeft")).toEqual(at(0));
    expect(tourKey(at(1), "Escape")).toBe("end");
    expect(tourKey(at(1), "Enter")).toEqual(at(1));
  });
});

describe("TourHost", () => {
  it("gives its children the demo project instead of the user's projects", () => {
    function Probe() {
      const { roots, selectedSlug } = useRoots();
      return (
        <ul data-selected={selectedSlug ?? ""}>
          {roots.map((row) => (
            <li key={row.slug}>{row.name}</li>
          ))}
        </ul>
      );
    }
    const real = {
      ...emptyRootsState,
      roots: [
        {
          slug: "client-secret-work",
          path: "/Users/someone/client-secret-work",
          name: "client-secret-work",
          is_agent: false,
          linked: true,
          status: { kind: "Synced" },
        },
      ],
      selectedSlug: "client-secret-work",
      providerDir: "/cloud",
      refreshRoots: async () => {},
      locked: false,
    } as unknown as RootsContextValue;

    setDemoMode(true);
    const html = renderToStaticMarkup(
      <TooltipProvider>
        <RootsContext.Provider value={real}>
          <TourHost onEnd={() => {}}>
            <Probe />
          </TourHost>
        </RootsContext.Provider>
      </TooltipProvider>,
    );
    expect(html).toContain(`<li>${DEMO_ROOT.name}</li>`);
    expect(html).toContain(`data-selected="${DEMO_ROOT.slug}"`);
    expect(html).not.toContain("client-secret-work");
  });
});

describe("endTour", () => {
  it("turns demo mode off before it refreshes the real roots", async () => {
    setDemoMode(true);
    const demoDuringRefresh: boolean[] = [];
    const refresh = vi.fn(async () => {
      demoDuringRefresh.push(isDemoMode());
    });
    await endTour({ refresh });
    expect(isDemoMode()).toBe(false);
    expect(refresh).toHaveBeenCalledOnce();
    expect(demoDuringRefresh).toEqual([false]);
  });
});
