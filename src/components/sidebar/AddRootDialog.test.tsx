import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import { emptyRootsState, RootsContext, type RootsContextValue } from "@/lib/roots";

import { AddRootDialog } from "./AddRootDialog";

// A closed dialog renders nothing; flatten it so the field and its error show up.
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

const SLUG_ERROR = "Use lowercase letters, digits and single hyphens";
const RESERVED_ERROR = "This name is reserved";

function render(defaultSlug: string): string {
  const value = {
    ...emptyRootsState,
    addProject: async () => {},
    locked: false,
  } as unknown as RootsContextValue;
  return renderToStaticMarkup(
    <RootsContext.Provider value={value}>
      <AddRootDialog path="/Users/x/git/notes" defaultSlug={defaultSlug} open onOpenChange={() => {}} />
    </RootsContext.Provider>,
  );
}

describe("AddRootDialog", () => {
  it("shows the slug rule error before submit for an invalid cloud name, none for a valid one", () => {
    const bad = render("Proj_Claude");
    expect(bad).toContain(SLUG_ERROR);
    expect(bad).toMatch(/<button(?=[^>]*type="submit")[^>]*\sdisabled=""/);

    const good = render("proj-claude");
    expect(good).not.toContain(SLUG_ERROR);
    expect(good).not.toMatch(/<button(?=[^>]*type="submit")[^>]*\sdisabled=""/);
  });

  it("refuses a reserved epoch name with its own error, but not a near miss", () => {
    const reserved = render("e-0123456789abcdef");
    expect(reserved).toContain(RESERVED_ERROR);
    expect(reserved).not.toContain(SLUG_ERROR);
    expect(reserved).toMatch(/<button(?=[^>]*type="submit")[^>]*\sdisabled=""/);

    const nearMiss = render("e-abc");
    expect(nearMiss).not.toContain(RESERVED_ERROR);
    expect(nearMiss).not.toMatch(/<button(?=[^>]*type="submit")[^>]*\sdisabled=""/);
  });
});
