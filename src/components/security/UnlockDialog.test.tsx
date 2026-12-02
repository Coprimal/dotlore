import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import { WipeCloudDataAlert } from "@/components/settings/WipeCloudDataAlert";
import { TooltipProvider } from "@/components/ui/tooltip";
import {
  emptyRootsState,
  RootsContext,
  type RootsContextValue,
} from "@/lib/roots";

import { submitUnlock, UnlockDialog } from "./UnlockDialog";

// A closed dialog renders nothing; flatten the primitives so their text shows.
// `UnlockDialog`'s own shell is a `Dialog` (always flattened). The
// `AlertDialog` root renders only when `open`, so the Wipe dialog nested in
// `UnlockDialog` (closed) cannot supply the forgot-password copy by itself.
vi.mock("@/components/ui/dialog", () => {
  const Pass = ({ children }: { children?: ReactNode }) => <div>{children}</div>;
  return {
    Dialog: Pass,
    DialogClose: Pass,
    DialogContent: Pass,
    DialogDescription: Pass,
    DialogFooter: Pass,
    DialogHeader: Pass,
    DialogOverlay: Pass,
    DialogPortal: Pass,
    DialogTitle: Pass,
    DialogTrigger: Pass,
  };
});

vi.mock("@/components/ui/alert-dialog", () => {
  const Pass = ({ children }: { children?: ReactNode }) => <div>{children}</div>;
  return {
    AlertDialog: ({ open, children }: { open?: boolean; children?: ReactNode }) =>
      open ? <div>{children}</div> : null,
    AlertDialogAction: ({ children }: { children?: ReactNode }) => (
      <button type="button">{children}</button>
    ),
    AlertDialogCancel: Pass,
    AlertDialogContent: Pass,
    AlertDialogDescription: Pass,
    AlertDialogFooter: Pass,
    AlertDialogHeader: Pass,
    AlertDialogMedia: Pass,
    AlertDialogOverlay: Pass,
    AlertDialogPortal: Pass,
    AlertDialogTitle: Pass,
    AlertDialogTrigger: Pass,
  };
});

function render(node: ReactNode): string {
  const value = {
    ...emptyRootsState,
    refreshRoots: async () => {},
    locked: false,
  } as unknown as RootsContextValue;
  return renderToStaticMarkup(
    <TooltipProvider>
      <RootsContext.Provider value={value}>{node}</RootsContext.Provider>
    </TooltipProvider>,
  );
}

const CHECKED = /checked=""|aria-checked="true"/;

describe("submitUnlock", () => {
  it("keeps the dialog open with the error when unlock fails", async () => {
    const unlock = vi.fn(async () => {
      throw "wrong password";
    });
    await expect(submitUnlock(unlock, "not the password")).resolves.toEqual({
      open: true,
      error: expect.stringContaining("wrong password"),
    });
  });

  it("closes the dialog when unlock succeeds", async () => {
    const unlock = vi.fn(async () => {});
    await expect(submitUnlock(unlock, "correct horse battery")).resolves.toEqual(
      { open: false },
    );
    expect(unlock).toHaveBeenCalledWith("correct horse battery");
  });
});

describe("UnlockDialog", () => {
  it("explains the wipe-and-resync fix in its forgot-password section", () => {
    // `initialForgotOpen` renders the "Forgot password?" section expanded
    // (SSR runs no events, so the link cannot be clicked here).
    const html = render(<UnlockDialog initialForgotOpen />);
    expect(html).toContain("wipe the cloud copy and sync again");
    expect(html).toContain("Wipe and set a new password…");
  });
});

describe("WipeCloudDataAlert", () => {
  it("starts with Encrypt sensitive files checked from initialEncrypt", () => {
    const checked = render(
      <WipeCloudDataAlert
        open
        onOpenChange={() => {}}
        initialEncrypt
        compareAndSet={false}
      />,
    );
    expect(checked).toContain("Encrypt sensitive files");
    expect(checked).toMatch(CHECKED);

    const unchecked = render(
      <WipeCloudDataAlert
        open
        onOpenChange={() => {}}
        initialEncrypt={false}
        compareAndSet={false}
      />,
    );
    expect(unchecked).not.toMatch(CHECKED);
  });
});
