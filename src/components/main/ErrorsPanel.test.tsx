import type { ComponentProps } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, describe, expect, it, vi } from "vitest";

import type { ErrorLogEntry } from "@/lib/ipc";
import { emptyRootsState, RootsContext, type RootsContextValue } from "@/lib/roots";
import type { RootRow } from "@/lib/types";

import { ErrorsPanel } from "./ErrorsPanel";

const { clicks, dismissError, clearErrors, removeRoot } = vi.hoisted(() => ({
  clicks: new Map<string, Array<(event?: { nativeEvent: Event }) => void>>(),
  dismissError: vi.fn(),
  clearErrors: vi.fn(),
  removeRoot: vi.fn(),
}));

vi.mock("@/lib/ipc", () => ({
  BLOCKED: Symbol("blocked"),
  recoverRoot: vi.fn(),
  removeRoot,
  relocateRoot: vi.fn(),
  forgetRoot: vi.fn(),
  syncNow: vi.fn(),
  dismissError,
  clearErrors,
  subscribeWork: () => () => {},
  getWorkSnapshot: () => ({
    inflight: 0,
    syncing: 0,
    banner: null,
    taskLabel: null,
    trackConfirm: null,
    errors: [],
  }),
}));

vi.mock("@/lib/pick", () => ({ pickLocalPath: vi.fn() }));

vi.mock("@/components/ui/button", async () => {
  const actual = await vi.importActual<typeof import("@/components/ui/button")>(
    "@/components/ui/button",
  );
  return {
    ...actual,
    Button: (props: ComponentProps<typeof actual.Button>) => {
      const key =
        props["aria-label"] ?? (typeof props.children === "string" ? props.children : null);
      if (typeof key === "string" && props.onClick) {
        const list = clicks.get(key) ?? [];
        list.push(props.onClick as (event?: { nativeEvent: Event }) => void);
        clicks.set(key, list);
      }
      return actual.Button(props);
    },
  };
});

function row(slug: string, status: RootRow["status"], linked = true): RootRow {
  return { slug, path: `/p/${slug}`, name: slug, is_agent: false, linked, status };
}

function render(
  roots: RootRow[],
  commandErrors: ErrorLogEntry[] = [],
  error: string | null = null,
): string {
  clicks.clear();
  return renderToStaticMarkup(
    <RootsContext.Provider value={renderValue(roots, commandErrors, error)}>
      <ErrorsPanel />
    </RootsContext.Provider>,
  );
}

/** The fixture `render` passes. */
function renderValue(
  roots: RootRow[] = [],
  commandErrors: ErrorLogEntry[] = [],
  error: string | null = null,
): RootsContextValue {
  return {
    ...emptyRootsState,
    providerDir: "/cloud",
    roots,
    error,
    selectRoot: () => {},
    selectFile: () => {},
    openResolver: () => {},
    openFirstConflict: () => {},
    closeResolver: () => {},
    setResolverDirty: () => {},
    showAllProjects: () => {},
    showStarred: () => {},
    showConflicts: () => {},
    showErrors: () => {},
    showTrash: () => {},
    showHistory: () => {},
    toggleStar: () => {},
    applyProvider: () => {},
    refreshRoots: async () => {},
    inflight: 0,
    busy: false,
    locked: false,
    banner: null,
    commandErrors,
    setBanner: () => {},
    addProject: async () => {},
  };
}

const failures: ErrorLogEntry[] = [
  { id: 7, message: "could not add /p/x: already tracked", at: 0 },
  { id: 3, message: "wipe failed", at: 0 },
];

describe("errors panel", () => {
  beforeEach(() => {
    dismissError.mockReset();
    clearErrors.mockReset();
  });

  it("shows the engine message and Recover for an Error root", () => {
    const html = render([row("a", { kind: "Error", detail: "invalid protection MAC for a" })]);
    expect(html).toContain(">Projects<");
    expect(html).not.toContain("Recent errors");
    expect(html).toContain("invalid protection MAC for a");
    expect(html).toContain(">Recover<");
    expect(html).toContain(">Go to location<");
  });

  it("offers neither Recover nor Go to location for a missing folder", () => {
    const html = render([row("a", { kind: "RootMissing" })]);
    expect(html).toContain("Folder missing");
    expect(html).not.toContain(">Recover<");
    expect(html).not.toContain(">Go to location<");
  });

  it("offers Unlink and Remove from Dotlore only for a missing folder", () => {
    const missing = render([row("a", { kind: "RootMissing" })]);
    expect(missing).toContain(">Unlink<");
    expect(missing).toContain(">Remove from Dotlore<");
    const failed = render([row("a", { kind: "Error", detail: "boom" })]);
    expect(failed).not.toContain(">Unlink<");
    expect(failed).not.toContain(">Remove from Dotlore<");
  });

  it("offers Choose new folder… for a missing project folder, not for an agent", () => {
    const project = render([row("a", { kind: "RootMissing" })]);
    expect(project).toContain(">Choose new folder…<");
    expect(project).toContain("If it moved, choose its new folder.");
    const agent = render([{ ...row("a", { kind: "RootMissing" }), is_agent: true }]);
    expect(agent).not.toContain("Choose new folder");
    expect(agent).toContain("If it moved, unlink it, then link it again");
  });

  it("unlinks a missing folder at once, without a dialog", () => {
    removeRoot.mockReset();
    render([row("a", { kind: "RootMissing" })]);
    // A tooltip trigger reads `nativeEvent` from the click.
    clicks.get("Unlink")?.[0]?.({ nativeEvent: new Event("click") });
    expect(removeRoot).toHaveBeenCalledExactlyOnceWith("a");
  });

  it("ignores a second Unlink while the first is in flight", () => {
    removeRoot.mockReset();
    removeRoot.mockReturnValue(new Promise(() => {}));
    render([row("a", { kind: "RootMissing" })]);
    const unlink = clicks.get("Unlink")?.[0];
    unlink?.({ nativeEvent: new Event("click") });
    unlink?.({ nativeEvent: new Event("click") });
    expect(removeRoot).toHaveBeenCalledExactlyOnceWith("a");
  });

  it("skips healthy and cloud-only roots", () => {
    const html = render([
      row("a", { kind: "Synced" }),
      row("b", { kind: "Error", detail: "boom" }, false),
    ]);
    expect(html).toContain("No errors.");
  });

  it("lists command errors alone without a Projects section", () => {
    const html = render([row("a", { kind: "Synced" })], failures);
    expect(html).toContain("Recent errors");
    expect(html).toContain("could not add /p/x: already tracked");
    expect(html).toContain("wipe failed");
    expect(html).toContain("font-path");
    expect(html).toContain("select-text");
    expect(html).toContain(">Clear all<");
    expect(html).not.toContain(">Projects<");
    expect(html).not.toContain("No errors.");
  });

  it("shows both sections when both kinds exist", () => {
    const html = render([row("a", { kind: "Error", detail: "boom" })], failures);
    expect(html).toContain(">Projects<");
    expect(html).toContain("Recent errors");
    expect(html.indexOf(">Projects<")).toBeLessThan(html.indexOf("Recent errors"));
  });

  it("lists the global sync error with its raw text in a disclosure", () => {
    const raw = "provider folder /cloud is missing";
    const html = render([], [], raw);
    expect(html).toContain("Cloud folder not found");
    expect(html).toContain("<details");
    expect(html).toContain(raw);
    expect(html).not.toContain("No errors.");
  });

  it("says No errors. when both are empty", () => {
    const html = render([], []);
    expect(html).toContain("No errors.");
    expect(html).not.toContain("Recent errors");
    expect(html).not.toContain(">Projects<");
  });

  it("dismisses one entry by id", () => {
    render([], failures);
    const dismiss = clicks.get("Dismiss");
    expect(dismiss).toHaveLength(2);
    dismiss?.[1]?.({ nativeEvent: new Event("click") });
    expect(dismissError).toHaveBeenCalledExactlyOnceWith(3);
  });

  it("clears every entry from the section header", () => {
    render([], failures);
    const clear = clicks.get("Clear all");
    expect(clear).toHaveLength(1);
    clear?.[0]?.();
    expect(clearErrors).toHaveBeenCalledOnce();
  });

  it("lists a root's notices as they are, without marking the root as an error", () => {
    const lines = [
      "docs/a?.md: cannot exist on this computer (has a character Windows does not allow), changes from Mac B wait until it is renamed",
      "changes from Mac C wait: git cannot merge them on this computer (boom)",
    ];
    const html = render([{ ...row("a", { kind: "Synced" }), notices: lines }]);
    for (const line of lines) expect(html).toContain(line);
    expect(html).toContain(">Notices<");
    expect(html).not.toContain("Sync stopped");
    expect(html).not.toContain("bg-status-error");
    expect(html).not.toContain(">Projects<");
    expect(html).not.toContain(">Retry sync<");
    expect(html).not.toContain("No errors.");
  });

  it("lists an app-wide notice", () => {
    const notice = "Dotlore may not be able to detect screen lock or sleep on this computer";
    const html = renderToStaticMarkup(
      <RootsContext.Provider
        value={{ ...renderValue(), appNotices: [`${notice}, so it may not lock.`] }}
      >
        <ErrorsPanel />
      </RootsContext.Provider>,
    );
    expect(html).toContain(notice);
    expect(html).toContain(">Notices<");
    expect(html).not.toContain("No errors.");
  });
});
