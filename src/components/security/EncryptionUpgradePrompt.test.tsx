import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import { TooltipProvider } from "@/components/ui/tooltip";
import { encryptionStatus } from "@/lib/ipc";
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

// SSR runs no effects: while `effects.run` is on, the component's
// `useEffect` runs its body at once, so its listeners subscribe.
const effects = vi.hoisted(() => ({
  run: false,
  onCycleEnd: null as null | (() => void),
}));

vi.mock("react", async () => {
  const actual = await vi.importActual<typeof import("react")>("react");
  return {
    ...actual,
    useEffect: (effect: () => void, deps?: unknown[]) => {
      if (effects.run) effect();
      else actual.useEffect(effect, deps);
    },
  };
});

vi.mock("@/lib/ipc", async () => {
  const actual = await vi.importActual<typeof import("@/lib/ipc")>("@/lib/ipc");
  return {
    ...actual,
    encryptionStatus: vi.fn(),
    onboardingState: vi.fn(async () => ({ pending: false })),
    listenCycle: vi.fn(async (handler: (running: boolean) => void) => {
      effects.onCycleEnd = () => handler(false);
      return () => {};
    }),
    listenSession: vi.fn(async () => () => {}),
  };
});

function render(
  node: ReactNode,
  overrides: Partial<RootsContextValue> = {},
): string {
  const value = {
    ...emptyRootsState,
    ...overrides,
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

describe("EncryptionUpgradePrompt cycle ends", () => {
  const read = vi.mocked(encryptionStatus);
  const flush = () => new Promise((done) => setTimeout(done, 0));

  /** Mount with `status` to read, then count the reads `cycles` cycle ends make. */
  async function readsAtCycleEnds(
    status: EncryptionStatus,
    cycles: number,
  ): Promise<number> {
    read.mockReset();
    read.mockResolvedValue(status);
    // Drop an earlier test's handler (assign, so tsc does not narrow it to null).
    Object.assign(effects, { onCycleEnd: null });
    effects.run = true;
    try {
      render(<EncryptionUpgradePrompt />, { providerDir: "/cloud" });
    } finally {
      effects.run = false;
    }
    await flush();
    // The mount read the status, and the listener subscribed.
    expect(read).toHaveBeenCalledTimes(1);
    expect(effects.onCycleEnd).not.toBeNull();

    read.mockClear();
    for (let i = 0; i < cycles; i++) {
      effects.onCycleEnd?.();
      await flush();
    }
    return read.mock.calls.length;
  }

  it("reads nothing at cycle ends once a choice is recorded", async () => {
    const status: EncryptionStatus = { ...UNDECIDED, choice: "plain" };
    expect(await readsAtCycleEnds(status, 5)).toBe(0);
  });

  // Each row shows no prompt and settles every other term of `steady`, so
  // only its own term keeps cycle ends reading.
  it.each<[string, EncryptionStatus]>([
    // A re-key from another Mac waits for this Mac's approval.
    [
      "a change waits for approval",
      { ...ON_ELSEWHERE, key_cached: true, pendingChange: "rekey" },
    ],
    // Encrypted elsewhere, no key here; no epoch id, so no info to show.
    ["this Mac has no key", { ...ON_ELSEWHERE, epoch_id: null }],
  ])("reads again at a cycle end while %s", async (_, status) => {
    expect(await readsAtCycleEnds(status, 1)).toBe(1);
  });
});
