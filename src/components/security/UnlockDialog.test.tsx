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

import { submitUnlock, unlockAction, UnlockDialog } from "./UnlockDialog";

const { unlock, approveRekey } = vi.hoisted(() => ({
  unlock: vi.fn(async (_password: string) => {}),
  approveRekey: vi.fn(async (_password: string) => {}),
}));

vi.mock("@/lib/ipc", async () => {
  const actual = await vi.importActual<typeof import("@/lib/ipc")>("@/lib/ipc");
  return { ...actual, unlock, approveRekey };
});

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

  it("approves the re-key with the typed password in approve mode", async () => {
    unlock.mockClear();
    approveRekey.mockClear();
    await expect(
      submitUnlock(unlockAction("approve"), "the new password"),
    ).resolves.toEqual({ open: false });
    expect(approveRekey).toHaveBeenCalledWith("the new password");
    expect(unlock).not.toHaveBeenCalled();
  });

  it("approves the re-key from plain unlock while a re-key is pending", async () => {
    // The old epoch's wrap would refuse the new password as wrong.
    unlock.mockClear();
    approveRekey.mockClear();
    await expect(
      submitUnlock(unlockAction("unlock", "rekey"), "the new password"),
    ).resolves.toEqual({ open: false });
    expect(approveRekey).toHaveBeenCalledWith("the new password");
    expect(unlock).not.toHaveBeenCalled();
  });

  it("still unlocks with the old password while a re-key is pending", async () => {
    unlock.mockClear();
    approveRekey.mockClear();
    approveRekey.mockRejectedValueOnce(new Error("wrong password"));
    await expect(
      submitUnlock(unlockAction("unlock", "rekey"), "the old password"),
    ).resolves.toEqual({ open: false });
    expect(unlock).toHaveBeenCalledWith("the old password");
  });

  it("waits for the dialog's pending-change read before routing a submit", async () => {
    // Autofill + Enter can submit before `encryptionStatus()` has resolved.
    unlock.mockClear();
    approveRekey.mockClear();
    let resolve: (change: "rekey" | null) => void = () => {};
    const pending = new Promise<"rekey" | null>((r) => {
      resolve = r;
    });
    const result = submitUnlock(unlockAction("unlock", pending), "the new password");
    await Promise.resolve();
    expect(approveRekey).not.toHaveBeenCalled();
    expect(unlock).not.toHaveBeenCalled();
    resolve("rekey");
    await expect(result).resolves.toEqual({ open: false });
    expect(approveRekey).toHaveBeenCalledWith("the new password");
    expect(unlock).not.toHaveBeenCalled();
  });

  it("shows why the approval failed when the unlock fails too", async () => {
    approveRekey.mockRejectedValueOnce("the new epoch is still downloading");
    unlock.mockRejectedValueOnce("Wrong password");
    await expect(
      submitUnlock(unlockAction("unlock", "rekey"), "the new password"),
    ).resolves.toEqual({
      open: true,
      error: "the new epoch is still downloading",
    });
    approveRekey.mockRejectedValueOnce("wrong password");
    unlock.mockRejectedValueOnce("Wrong password");
    await expect(
      submitUnlock(unlockAction("unlock", "rekey"), "a typo"),
    ).resolves.toEqual({ open: true, error: "Wrong password" });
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
