import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(),
}));

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import { DEMO_ROOT, DemoModeError, isDemoMode, setDemoMode } from "./demo";
import * as ipc from "./ipc";
import { listenOpenUnlock, takeOpenUnlock } from "./types";

// Contract for task 8.2 (security: the tour has no side effects).
//
// - `@/lib/demo` (not `ipc.ts`) exports `setDemoMode(on: boolean)`,
//   `isDemoMode(): boolean`, `DemoModeError` (an `Error` subclass), and the
//   demo project `DEMO_ROOT: RootRow` (a made-up path such as
//   `~/Projects/demo-app`, never a real one). `demo.ts` imports no ipc, so
//   `ipc.ts` can import it, and these never show up as ipc wrappers.
// - Every ipc wrapper (and `types.ts`'s `takeOpenUnlock` / `listenOpenUnlock`)
//   goes through `call(cmd, args)` / `on(...)` in `tauri-gate.ts`, the only
//   module importing `invoke` and `listen` (checked below). While demo
//   mode is on, `call` answers the commands in `DEMO_READS` below from a table
//   in `demo.ts`, keyed by command name, and rejects every other command with
//   `DemoModeError` — without calling `invoke`. `DEMO_READS` is what the tour
//   window reads on mount: `FileTree` (tracked files, conflicts, entries, max
//   file size), `FileViewer` (file, encryption status), `Footer` (conflicts,
//   upload state), `UpdateBadge`, `sensitive-files` (`listRoots`), the
//   sidebar's Trash count (`listTrash`, an empty trash), and the
//   title bar's `SettingsPopover` (`takeOpenSettings`, demo value `false`).
// - The classification below is closed: an export that is not a demo read, a
//   `listen*` wrapper, a local helper (`LOCAL_HELPERS`, they run no command)
//   or `applyTrackBatch` counts as a command and must reject in demo mode,
//   so a wrapper added later is covered without touching this test.
// - `applyTrackBatch` reports its errors instead of rejecting: in demo mode it
//   resolves and must not reach `invoke`.
// - Each `listen*` wrapper drops an event that arrives while demo mode is on,
//   even when it was attached before demo mode started (App's listeners attach
//   at mount and stay attached).
// - Not pinned: whether a demo refusal also lands in the banner / error log.

/** Read commands the tour answers from `demo.ts`'s table. */
const DEMO_READS = [
  "listRoots",
  "trackedFiles",
  "listEntries",
  "conflicts",
  "maxFileMb",
  "readFile",
  "encryptionStatus",
  "cloudUpload",
  "updateAvailable",
  // The sidebar's Trash count: an empty demo trash, never the user's.
  "listTrash",
  // `SettingsPopover`'s mount effect: answered (false) in demo mode, so the
  // real one-shot flag is not consumed and the mount does not reject.
  "takeOpenSettings",
] as const;

/** Exports that run no command themselves (`runTask` only runs its `op`). */
const LOCAL_HELPERS = new Set([
  "answerTrackConfirm",
  "subscribeWork",
  "getWorkSnapshot",
  "setBanner",
  "reportError",
  "dismissError",
  "clearErrors",
  "runTask",
]);

const isListen = (name: string) => /^listen[A-Z]/.test(name);

const slug = DEMO_ROOT.slug;
const rel = "CLAUDE.md";

/** Arguments for wrappers whose parameters are not plain strings. */
const ARGS: Record<string, unknown[]> = {
  resolveConflict: [slug, rel, [], "text"],
  resolveBinary: [slug, rel, "live", null],
  restoreTrash: [slug, "2026-12-01", "p1", null, "keep_both"],
  restoreHistory: [slug, rel, "abc123", "keep_both"],
  deleteTrash: [slug, "2026-12-01", "p1", null],
  wipeCloudData: [{ encrypt: false }],
  setLockPolicy: [{ kind: "until_quit" }],
  setEncryptionChoice: ["plain", null],
  trackEntry: [slug, rel, {}],
  setDefaultPatterns: [["CLAUDE.md"]],
  setPatternCatalog: ["claude", ["CLAUDE.md"]],
  setSensitivePatterns: [[".env*"]],
  setMaxFileMb: [50],
  setMaxSeedFolderMb: [50],
  setTrashMaxMb: [500],
  setLoginItem: [true],
};
const DEFAULT_ARGS = [slug, rel, "x", "x"];

type AnyFn = (...args: unknown[]) => unknown;

function exportedFunctions(): [string, AnyFn][] {
  return Object.entries(ipc).filter(
    (entry): entry is [string, AnyFn] => typeof entry[1] === "function",
  );
}

/** A synchronous throw counts as a rejection too. */
const settle = (fn: AnyFn, args: unknown[]) =>
  Promise.resolve().then(() => fn(...args));

const invokeMock = vi.mocked(invoke);
const listenMock = vi.mocked(listen);

beforeEach(() => {
  invokeMock.mockReset();
  invokeMock.mockResolvedValue("from invoke");
  listenMock.mockReset();
  listenMock.mockResolvedValue(() => {});
  ipc.clearErrors();
});

afterEach(() => {
  setDemoMode(false);
});

describe("demo mode in ipc.ts", () => {
  it("answers the tour's reads from demo data and refuses every other command, never calling invoke", async () => {
    setDemoMode(true);
    expect(isDemoMode()).toBe(true);
    const functions = exportedFunctions();
    const names = functions.map(([name]) => name);
    for (const read of DEMO_READS) expect(names, read).toContain(read);

    for (const [name, fn] of functions) {
      if (LOCAL_HELPERS.has(name) || isListen(name)) continue;
      if (name === "applyTrackBatch") continue;
      const args = ARGS[name] ?? DEFAULT_ARGS;
      if ((DEMO_READS as readonly string[]).includes(name)) {
        const value = await settle(fn, args);
        expect(value, name).not.toBeUndefined();
        expect(value, name).not.toBe("from invoke");
      } else {
        await expect(settle(fn, args), name).rejects.toBeInstanceOf(
          DemoModeError,
        );
      }
    }

    // `listRoots` shows the demo project, nothing of the user's.
    const roots = await ipc.listRoots();
    expect(roots.map((row) => row.name)).toContain(DEMO_ROOT.name);
    // `types.ts`'s own command: nothing pending, the real flag not consumed.
    await expect(takeOpenUnlock()).resolves.toBe(false);
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("applies no track or untrack mark while demo mode is on", async () => {
    setDemoMode(true);
    for (const action of ["track", "untrack"] as const) {
      await ipc.applyTrackBatch(slug, [{ rel, action }]);
    }
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("drops events while demo mode is on, for listeners attached before it started", async () => {
    const wrappers = exportedFunctions().filter(([name]) => isListen(name));
    expect(wrappers.map(([name]) => name)).toContain("listenStatus");
    for (const [name, wrapper] of wrappers) {
      const handler = vi.fn();
      await wrapper(handler);
      const deliver = listenMock.mock.calls.at(-1)?.[1] as
        | ((event: { payload: unknown }) => void)
        | undefined;
      expect(deliver, name).toBeTypeOf("function");

      setDemoMode(true);
      deliver!({ payload: "event" });
      expect(handler, name).not.toHaveBeenCalled();

      setDemoMode(false);
      deliver!({ payload: "event" });
      expect(handler, name).toHaveBeenCalledOnce();
    }
  });

  it("holds a tray Unlock click made during the tour until the tour ends", async () => {
    const handler = vi.fn();
    await listenOpenUnlock(handler);
    const deliver = listenMock.mock.calls.at(-1)?.[1] as (event: {
      payload: unknown;
    }) => void;
    expect(listenMock.mock.calls.at(-1)?.[0]).toBe("dotlore://open-unlock");

    setDemoMode(true);
    deliver({ payload: null });
    deliver({ payload: null });
    expect(handler).not.toHaveBeenCalled();

    // Once, however many clicks the tour held.
    setDemoMode(false);
    expect(handler).toHaveBeenCalledOnce();
    deliver({ payload: null });
    expect(handler).toHaveBeenCalledTimes(2);
  });

  it("calls the backend again once demo mode is off", async () => {
    setDemoMode(true);
    await ipc.listRoots();
    setDemoMode(false);
    expect(isDemoMode()).toBe(false);

    invokeMock.mockResolvedValue([]);
    await expect(ipc.listRoots()).resolves.toEqual([]);
    await ipc.syncNow();
    expect(invokeMock.mock.calls.map(([cmd]) => cmd)).toEqual([
      "list_roots",
      "sync_now",
    ]);
  });
});

/** The only module that may import `invoke` and `listen`. */
const GATE = "./tauri-gate.ts";

/** Tauri modules other files may import: they run no command and no event. */
const ALLOWED_TAURI = new Set([
  "@tauri-apps/api/app",
  "@tauri-apps/api/window",
  "@tauri-apps/plugin-dialog",
  "@tauri-apps/plugin-opener",
]);

/** Every `@tauri-apps/...` module a source text imports or names. */
function tauriSpecifiers(source: string): string[] {
  return [...source.matchAll(/["'](@tauri-apps\/[^"']+)["']/g)].map(
    (match) => match[1],
  );
}

describe("one gate to the backend", () => {
  const sources = import.meta.glob<string>("../**/*.{ts,tsx}", {
    query: "?raw",
    import: "default",
    eager: true,
  });

  it("finds an offending import", () => {
    expect(
      tauriSpecifiers('import { invoke } from "@tauri-apps/api/core";'),
    ).toEqual(["@tauri-apps/api/core"]);
  });

  it("leaves invoke and listen to the gate module", () => {
    expect(Object.keys(sources)).toContain(GATE);
    expect(Object.keys(sources)).toContain("./ipc.ts");
    expect(Object.keys(sources)).toContain("../App.tsx");
    const offending: string[] = [];
    for (const [file, source] of Object.entries(sources)) {
      // Tests mock these modules; they never run them.
      if (/\.test\.tsx?$/.test(file)) continue;
      for (const specifier of tauriSpecifiers(source)) {
        if (ALLOWED_TAURI.has(specifier)) continue;
        if (file === GATE) {
          if (
            specifier === "@tauri-apps/api/core" ||
            specifier === "@tauri-apps/api/event"
          ) {
            continue;
          }
        }
        offending.push(`${file}: ${specifier}`);
      }
    }
    expect(offending).toEqual([]);
  });
});
