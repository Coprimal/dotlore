import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, it, vi } from "vitest";

import { TooltipProvider } from "@/components/ui/tooltip";
import {
  emptyRootsState,
  RootsContext,
  type RootsContextValue,
} from "@/lib/roots";
import type { FileContent, RootRow, SessionPayload } from "@/lib/types";

import { FilePane, FileViewer, sessionAction } from "./FileViewer";

const row: RootRow = {
  slug: "dotlore",
  path: "/Users/demo/git/dotlore",
  name: "dotlore",
  is_agent: false,
  linked: true,
  status: { kind: "Synced" },
};

function renderViewer(): string {
  const value: RootsContextValue = {
    ...emptyRootsState,
    roots: [row],
    selectedSlug: row.slug,
    selectedRel: "CLAUDE.md",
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
    commandErrors: [],
    setBanner: () => {},
    addProject: async () => {},
  };
  return renderToStaticMarkup(
    <TooltipProvider>
      <RootsContext.Provider value={value}>
        <FileViewer slug={row.slug} rel="CLAUDE.md" />
      </RootsContext.Provider>
    </TooltipProvider>,
  );
}

function wordWrapButton(html: string): string {
  const match = html.match(/<button[^>]*aria-label="Word wrap"[^>]*>/i);
  if (!match) throw new Error(`no word-wrap button in:\n${html}`);
  return match[0];
}

describe("FileViewer word wrap", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("starts wrapped when no preference is stored", () => {
    expect(wordWrapButton(renderViewer())).toContain('aria-pressed="true"');
  });

  it("keeps an explicit off preference", () => {
    vi.stubGlobal("localStorage", { getItem: () => "0", setItem: () => {} });
    expect(wordWrapButton(renderViewer())).toContain('aria-pressed="false"');
  });
});

function renderPane(
  content: FileContent | null,
  error: string | null = null,
): string {
  return renderToStaticMarkup(
    <TooltipProvider>
      <FilePane
        rel="CLAUDE.md"
        content={content}
        error={error}
        actions={<button type="button" aria-label="Restore" />}
      />
    </TooltipProvider>,
  );
}

describe("FilePane", () => {
  it("renders the given actions and no Star or Remove controls", () => {
    const html = renderPane(null);
    expect(html).toContain('aria-label="Restore"');
    expect(html).not.toContain('aria-label="Star"');
    expect(html).not.toContain('aria-label="Unstar"');
    expect(html).not.toContain('aria-label="Remove from Dotlore"');
  });

  it("shows too-large and binary messages", () => {
    const base = {
      text: null,
      binary: false,
      too_large: false,
      bytes_len: 70 * 1024 * 1024,
    };
    expect(renderPane({ ...base, too_large: true })).toContain(
      "File too large to preview (70.0 MB)",
    );
    expect(renderPane({ ...base, binary: true })).toContain(
      "Binary file — 70.0 MB",
    );
  });

  it("shows the locked placeholder with an Unlock button, no content", () => {
    // The backend's `LOCKED_ERROR` literal (mirrored in `src/lib/types.ts`).
    const html = renderPane(null, "locked: unlock Dotlore to continue");
    expect(html).toMatch(/<button[^>]*aria-label="[^"]*Unlock[^"]*"/);
    expect(html).not.toContain('aria-label="Loading file"');
  });
});

describe("sessionAction", () => {
  const lockedPayload: SessionPayload = {
    encryption_on: true,
    unlocked: false,
    notice: null,
  };
  const unlockedPayload: SessionPayload = { ...lockedPayload, unlocked: true };
  const plainPayload: SessionPayload = {
    ...lockedPayload,
    encryption_on: false,
  };

  it("re-reads a shown or loading pane when the session locks", () => {
    expect(sessionAction(lockedPayload, false)).toBe("reread");
  });

  it("re-reads a locked pane when the session unlocks", () => {
    expect(sessionAction(unlockedPayload, true)).toBe("reread");
  });

  it("re-reads a locked pane when encryption turns off", () => {
    expect(sessionAction(plainPayload, true)).toBe("reread");
  });

  it("does nothing otherwise", () => {
    expect(sessionAction(lockedPayload, true)).toBe("none");
    expect(sessionAction(unlockedPayload, false)).toBe("none");
    expect(sessionAction(plainPayload, false)).toBe("none");
  });
});
