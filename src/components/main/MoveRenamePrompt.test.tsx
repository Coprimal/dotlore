import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import { emptyRootsState, RootsContext, type RootsContextValue } from "@/lib/roots";

import { MoveRenamePrompt, renameOffer } from "./MoveRenamePrompt";

vi.mock("@/lib/ipc", () => ({
  BLOCKED: Symbol("blocked"),
  setRootName: vi.fn(async () => {}),
}));

// A closed dialog renders nothing; flatten it so its text and actions show up.
vi.mock("@/components/ui/alert-dialog", () => {
  const Pass = ({ children }: { children?: ReactNode }) => <div>{children}</div>;
  return {
    AlertDialog: Pass,
    AlertDialogContent: Pass,
    AlertDialogHeader: Pass,
    AlertDialogFooter: Pass,
    AlertDialogTitle: Pass,
    AlertDialogDescription: Pass,
    AlertDialogCancel: Pass,
    AlertDialogAction: ({ children }: { children?: ReactNode }) => (
      <button type="button">{children}</button>
    ),
  };
});

describe("renameOffer", () => {
  it("offers the picked folder's name only when it differs and is a valid name", () => {
    expect(renameOffer("ThiGarden", "/x/RiddleGarden")).toBe("RiddleGarden");
    expect(renameOffer("ThiGarden", "C:\\x\\RiddleGarden")).toBe("RiddleGarden");
    expect(renameOffer("ThiGarden", "/x/ThiGarden/")).toBeNull();
    expect(renameOffer("ThiGarden", "/x/Riddle\u0007Garden")).toBeNull();
    expect(renameOffer("ThiGarden", "/x/Riddle\u202EGarden")).toBeNull();
    expect(renameOffer("ThiGarden", `/x/${"a".repeat(65)}`)).toBeNull();
  });
});

describe("MoveRenamePrompt", () => {
  it("asks to rename to the new folder name, with both choices", () => {
    const value = {
      ...emptyRootsState,
      refreshRoots: async () => {},
      locked: false,
    } as unknown as RootsContextValue;
    const html = renderToStaticMarkup(
      <RootsContext.Provider value={value}>
        <MoveRenamePrompt
          offer={{ slug: "garden", previousName: "ThiGarden", newName: "RiddleGarden" }}
          onDone={() => {}}
        />
      </RootsContext.Provider>,
    );
    expect(html).toContain("Rename to &quot;RiddleGarden&quot;?");
    expect(html).toContain("Rename</button>");
    expect(html).toContain("Keep name</button>");
  });
});
