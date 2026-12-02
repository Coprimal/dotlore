import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import { TooltipProvider } from "@/components/ui/tooltip";
import {
  emptyRootsState,
  RootsContext,
  type RootsContextValue,
} from "@/lib/roots";
import type { EncryptionStatus } from "@/lib/types";

import {
  EncryptionUpgradePrompt,
  upgradePromptState,
} from "./EncryptionUpgradePrompt";

// Shapes assumed for task 6.3 (`EncryptionUpgradePrompt.tsx`):
// - `upgradePromptState(status, onboardingPending, hasSecret, seenEpochIds,
//   busy, confirming)` with `seenEpochIds: readonly string[]` (the epoch ids
//   whose "turned on elsewhere" info was already shown, from `localStorage`).
// - `<EncryptionUpgradePrompt initialState initialStatus />`: test-only props
//   (like `UnlockDialog`'s `initialForgotOpen`) that mount it open in that
//   state, since SSR runs no effects.

// A closed dialog renders nothing; flatten the primitives so their text shows.
// The real `DialogContent` renders a close button (`data-slot="dialog-close"`)
// unless `showCloseButton={false}`; these mocks keep that, and mark every
// other way to dismiss (`DialogClose`, `DialogFooter`'s close button,
// `AlertDialogCancel`), so the no-close-button check below can fail.
vi.mock("@/components/ui/dialog", () => {
  const Pass = ({ children }: { children?: ReactNode }) => <div>{children}</div>;
  const Close = () => (
    <button type="button" data-slot="dialog-close">
      Close
    </button>
  );
  return {
    Dialog: ({ open, children }: { open?: boolean; children?: ReactNode }) =>
      open ? <div>{children}</div> : null,
    DialogClose: Close,
    DialogContent: ({
      children,
      showCloseButton = true,
    }: {
      children?: ReactNode;
      showCloseButton?: boolean;
    }) => (
      <div>
        {children}
        {showCloseButton && <Close />}
      </div>
    ),
    DialogDescription: Pass,
    DialogFooter: ({
      children,
      showCloseButton = false,
    }: {
      children?: ReactNode;
      showCloseButton?: boolean;
    }) => (
      <div>
        {children}
        {showCloseButton && <Close />}
      </div>
    ),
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
    AlertDialogCancel: ({ children }: { children?: ReactNode }) => (
      <button type="button" data-slot="alert-dialog-cancel">
        {children}
      </button>
    ),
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

/** A plain, never-asked cloud whose settings are merged. */
const UNDECIDED: EncryptionStatus = {
  enabled: false,
  unlocked: false,
  policy: { kind: "until_quit" },
  outdated_devices: [],
  notice: null,
  choice: null,
  joining: false,
  settings_merged: true,
  cloud_has_peer_data: true,
  epoch_id: "e1",
  enabled_by: null,
  key_cached: false,
};

/** Another Mac turned encryption on (format 2); this Mac has no key wrap. */
const ON_ELSEWHERE: EncryptionStatus = {
  ...UNDECIDED,
  enabled: true,
  choice: "encrypted",
  epoch_id: "e2",
  enabled_by: "Work Mac",
};

type Row = {
  name: string;
  status: EncryptionStatus;
  pending?: boolean;
  hasSecret?: boolean;
  seen?: readonly string[];
  busy?: boolean;
  confirming?: boolean;
  want: "choice" | "info" | "none";
};

describe("upgradePromptState", () => {
  it("asks once per undecided cloud, only on merged settings, and tells about a key set elsewhere", () => {
    const rows: Row[] = [
      { name: "undecided", status: UNDECIDED, want: "choice" },
      {
        name: "encrypted choice on a plain cloud",
        status: { ...UNDECIDED, choice: "encrypted" },
        want: "choice",
      },
      {
        name: "latched open by its own wipe",
        status: UNDECIDED,
        busy: true,
        confirming: true,
        want: "choice",
      },
      { name: "another task running", status: UNDECIDED, busy: true, want: "none" },
      { name: "chose plain", status: { ...UNDECIDED, choice: "plain" }, want: "none" },
      {
        name: "format 2 with a cached key",
        status: { ...ON_ELSEWHERE, key_cached: true },
        want: "none",
      },
      { name: "joining", status: { ...UNDECIDED, joining: true }, want: "none" },
      {
        name: "settings not merged",
        status: { ...UNDECIDED, settings_merged: false },
        want: "none",
      },
      { name: "onboarding pending", status: UNDECIDED, pending: true, want: "none" },
      { name: "no Secret file", status: UNDECIDED, hasSecret: false, want: "none" },
      // `hasSecret` is computed only on the choice path, so info ignores it.
      {
        name: "turned on elsewhere",
        status: ON_ELSEWHERE,
        hasSecret: false,
        want: "info",
      },
      {
        name: "turned on elsewhere, already shown",
        status: ON_ELSEWHERE,
        seen: ["e2"],
        want: "none",
      },
    ];
    const state = (row: Omit<Row, "name" | "want">) =>
      upgradePromptState(
        row.status,
        row.pending ?? false,
        row.hasSecret ?? true,
        row.seen ?? [],
        row.busy ?? false,
        row.confirming ?? false,
      );
    for (const row of rows) {
      expect(state(row), row.name).toBe(row.want);
    }

    // A status push that finishes the merge turns the prompt on.
    expect(state({ status: { ...UNDECIDED, settings_merged: false } })).toBe("none");
    expect(state({ status: { ...UNDECIDED, settings_merged: true } })).toBe("choice");
  });
});

describe("EncryptionUpgradePrompt", () => {
  it("must be answered: no close button or cancel", () => {
    const html = render(
      <EncryptionUpgradePrompt initialState="choice" initialStatus={UNDECIDED} />,
    );
    // It really rendered open, with the choice.
    expect(html).toContain("Encrypt sensitive files (recommended)");
    expect(html).not.toContain('data-slot="dialog-close"');
    expect(html).not.toContain('data-slot="alert-dialog-cancel"');
  });
});
