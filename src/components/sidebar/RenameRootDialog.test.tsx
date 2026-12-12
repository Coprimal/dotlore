import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import { emptyRootsState, RootsContext, type RootsContextValue } from "@/lib/roots";

import { RenameRootDialog, renameInvalid, renameValue } from "./RenameRootDialog";

// A closed dialog renders nothing; flatten it so the field shows up.
vi.mock("@/components/ui/dialog", () => {
  const Pass = ({ children }: { children?: ReactNode }) => <div>{children}</div>;
  return {
    Dialog: Pass,
    DialogContent: Pass,
    DialogDescription: Pass,
    DialogFooter: Pass,
    DialogHeader: Pass,
    DialogTitle: Pass,
  };
});

describe("renameValue", () => {
  it("trims the name and maps an empty one to null", () => {
    expect(renameValue("  Notes  ")).toBe("Notes");
    expect(renameValue("")).toBeNull();
    expect(renameValue("   ")).toBeNull();
  });
});

describe("renameInvalid", () => {
  it("counts code points, so 64 emoji are valid and 65 are not", () => {
    expect(renameInvalid("😀".repeat(64))).toBe(false);
    expect(renameInvalid("😀".repeat(65))).toBe(true);
  });
});

describe("RenameRootDialog", () => {
  it("shows the title and the current name in the input", () => {
    const value = {
      ...emptyRootsState,
      refreshRoots: async () => {},
    } as unknown as RootsContextValue;
    const html = renderToStaticMarkup(
      <RootsContext.Provider value={value}>
        <RenameRootDialog
          open
          onOpenChange={() => {}}
          slug="notes"
          current="My Notes"
          writeDisabled={false}
        />
      </RootsContext.Provider>,
    );
    expect(html).toContain("Rename project");
    expect(html).toMatch(/<input(?=[^>]*value="My Notes")/);
  });
});
