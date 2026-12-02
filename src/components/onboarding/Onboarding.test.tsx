import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import {
  BLOCKED_MESSAGE,
  type ConfirmResult,
} from "@/components/security/EncryptionChoice";
import { TooltipProvider } from "@/components/ui/tooltip";
import {
  emptyRootsState,
  RootsContext,
  type RootsContextValue,
} from "@/lib/roots";
import type { EncryptionStatus } from "@/lib/types";

import {
  canFinishNonChoice,
  confirmShown,
  nextStep,
  Onboarding,
  onboardingStep,
  runFinish,
  shouldImportAgents,
} from "./Onboarding";

// Shapes assumed for task 7.2 (`Onboarding.tsx`):
// - `onboardingStep(stored, status)`: `stored = { providerDir: string | null }`
//   (what a relaunch finds stored), `status: OnboardingState` (`{ pending }`).
//   Returns a step id: "cloud-folder" | "encryption" | "done". Steps that store
//   nothing (Phase 8's tour) are never returned, so a relaunch skips them.
// - Phase 8 (task 8.4): `nextStep(id)` (today private) is exported and walks
//   the STEPS order "cloud-folder" -> "tour" -> "encryption"; `OnboardingStepId`
//   gains "tour". The tour step does not call `next` when the tour ends:
//   Finish and Skip tour both end App's tour, `Onboarding` mounts again, and
//   `onboardingStep` (the tour stores nothing) returns "encryption". The step
//   calls `next` only when no tour starts (no `startTour`, or App refuses).
// - `runFinish({ confirm, finishOnboarding, importInstalledAgents })`:
//   `confirm: () => Promise<ConfirmResult>` answers the encryption step
//   (`{ open: false }` at once after EncryptionChoice's own `runConfirm`
//   settled; `confirmShown` for Continue / Later / the unlocked auto-finish).
//   Only after `{ open: false }` it awaits `finishOnboarding()`, then
//   `importInstalledAgents()` (any `() => Promise<unknown>`, e.g. App's
//   `importAgentsWhenReady`). Resolves the confirm's result; an open result
//   calls neither.
// - `confirmShown(shown, readStatus, onChanged)`: re-reads the status and
//   confirms only when `canFinishNonChoice(variant, epoch_id, fresh)` holds.
// - `shouldImportAgents(onboardingState)`: false while pending; both App call
//   sites (`applyProvider`, the launch effect) gate the agent import on it.
// - `<Onboarding initialStep initialStatus />`: test-only props (like
//   `EncryptionUpgradePrompt`'s) that mount it on that step with that
//   `encryption_status`, since SSR runs no effects. The placeholder carries
//   `aria-busy="true"`. Buttons carry `aria-label` = their text (tooltips).

// Flatten the dialog primitives (as in `src/components/security/*.test.tsx`)
// so anything the step renders through them shows in the markup.
vi.mock("@/components/ui/dialog", () => {
  const Pass = ({ children }: { children?: ReactNode }) => <div>{children}</div>;
  return {
    Dialog: ({ open, children }: { open?: boolean; children?: ReactNode }) =>
      open ? <div>{children}</div> : null,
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
    providerDir: "/cloud",
    refreshRoots: async () => {},
    locked: false,
  } as unknown as RootsContextValue;
  return renderToStaticMarkup(
    <TooltipProvider>
      <RootsContext.Provider value={value}>{node}</RootsContext.Provider>
    </TooltipProvider>,
  );
}

/** `encrypted` left on a plain cloud still counts as undecided (rule 11). */
const UNDECIDED: EncryptionStatus = {
  enabled: false,
  unlocked: false,
  policy: { kind: "until_quit" },
  outdated_devices: [],
  notice: null,
  choice: "encrypted",
  joining: false,
  settings_merged: true,
  cloud_has_peer_data: true,
  epoch_id: "e1",
  enabled_by: null,
  key_cached: false,
};

/** Format 2 decides over a disagreeing `plain` choice (rule 11). */
const ENCRYPTED: EncryptionStatus = {
  ...UNDECIDED,
  enabled: true,
  choice: "plain",
  epoch_id: "e2",
  enabled_by: "Work Mac",
};

const PLAIN: EncryptionStatus = { ...UNDECIDED, choice: "plain" };

const CHOICE = "Encrypt sensitive files (recommended)";
const ENCRYPTED_TEXT =
  "This cloud folder is encrypted. Enter the password to receive sensitive files on this Mac.";
const PLAIN_TEXT =
  "Sensitive files in this cloud folder are not encrypted. You can change it in Settings.";
const button = (label: string) => `aria-label="${label}"`;

function step(status: EncryptionStatus): string {
  return render(<Onboarding initialStep="encryption" initialStatus={status} />);
}

describe("onboardingStep", () => {
  it("goes cloud folder, then encryption, then done, and resumes after a relaunch", () => {
    const rows: [string, string | null, boolean, string][] = [
      ["fresh install", null, true, "cloud-folder"],
      // Quit after choosing the cloud folder: resume at the encryption step.
      ["relaunch with the cloud folder set", "/cloud", true, "encryption"],
      // Finished, or an existing user updating: never sees onboarding.
      ["done", "/cloud", false, "done"],
    ];
    for (const [name, providerDir, pending, want] of rows) {
      expect(onboardingStep({ providerDir }, { pending }), name).toBe(want);
    }
  });
});

describe("tour step", () => {
  it("sits between the cloud folder and the encryption step, which Skip tour reaches", () => {
    expect(nextStep("cloud-folder")).toBe("tour");
    // A step skipped without a tour leaves through `next`; after Finish or
    // Skip tour, `Onboarding` remounts and `onboardingStep` says "encryption".
    expect(nextStep("tour")).toBe("encryption");
  });
});

describe("shouldImportAgents", () => {
  it("imports installed agents only once onboarding is done", () => {
    expect(shouldImportAgents({ pending: true })).toBe(false);
    expect(shouldImportAgents({ pending: false })).toBe(true);
  });
});

describe("runFinish", () => {
  function deps(confirm: () => Promise<ConfirmResult>) {
    const log: string[] = [];
    return {
      log,
      confirm,
      finishOnboarding: vi.fn(async () => {
        await Promise.resolve();
        log.push("finish");
      }),
      importInstalledAgents: vi.fn(async () => {
        log.push("import");
      }),
    };
  }

  it("publishes nothing before the encryption step is confirmed, then finishes and imports once", async () => {
    let answer!: (result: ConfirmResult) => void;
    const d = deps(
      () => new Promise<ConfirmResult>((resolve) => (answer = resolve)),
    );
    const run = runFinish(d);
    for (let i = 0; i < 5; i++) await Promise.resolve();
    expect(d.finishOnboarding).not.toHaveBeenCalled();
    expect(d.importInstalledAgents).not.toHaveBeenCalled();

    answer({ open: false });
    await expect(run).resolves.toEqual({ open: false });
    expect(d.log).toEqual(["finish", "import"]);
    expect(d.importInstalledAgents).toHaveBeenCalledOnce();
  });

  it("finishes nothing and imports nothing on an open result", async () => {
    const open: ConfirmResult = { open: true, message: BLOCKED_MESSAGE };
    const d = deps(async () => open);
    await expect(runFinish(d)).resolves.toEqual(open);
    expect(d.finishOnboarding).not.toHaveBeenCalled();
    expect(d.importInstalledAgents).not.toHaveBeenCalled();
  });
});

describe("confirmShown", () => {
  function finishFrom(
    shown: EncryptionStatus,
    readStatus: () => Promise<EncryptionStatus>,
  ) {
    const onChanged = vi.fn();
    const finishOnboarding = vi.fn(async () => {});
    const importInstalledAgents = vi.fn(async () => {});
    const run = runFinish({
      confirm: () => confirmShown(shown, readStatus, onChanged),
      finishOnboarding,
      importInstalledAgents,
    });
    return { run, onChanged, finishOnboarding, importInstalledAgents };
  }

  it("finishes and imports once when the re-read still shows the same card", async () => {
    for (const shown of [ENCRYPTED, PLAIN]) {
      const f = finishFrom(shown, async () => ({ ...shown }));
      await expect(f.run).resolves.toEqual({ open: false });
      expect(f.finishOnboarding).toHaveBeenCalledOnce();
      expect(f.importInstalledAgents).toHaveBeenCalledOnce();
      expect(f.onChanged).not.toHaveBeenCalled();
    }
  });

  it("unsettled or changed re-read ⇒ no finish, no import", async () => {
    const rows: [string, EncryptionStatus, EncryptionStatus][] = [
      ["settings not merged", PLAIN, { ...PLAIN, settings_merged: false }],
      ["joining", ENCRYPTED, { ...ENCRYPTED, joining: true }],
      ["now undecided", PLAIN, UNDECIDED],
      ["now encrypted", PLAIN, ENCRYPTED],
      ["now plain", ENCRYPTED, PLAIN],
      ["another epoch", ENCRYPTED, { ...ENCRYPTED, epoch_id: "e3" }],
    ];
    for (const [name, shown, fresh] of rows) {
      expect(
        canFinishNonChoice(
          shown.enabled ? "encrypted" : "plain",
          shown.epoch_id,
          fresh,
        ),
        name,
      ).toBe(false);
      const f = finishFrom(shown, async () => fresh);
      const result = await f.run;
      expect(result.open, name).toBe(true);
      expect(f.onChanged, name).toHaveBeenCalledExactlyOnceWith(fresh);
      expect(f.finishOnboarding, name).not.toHaveBeenCalled();
      expect(f.importInstalledAgents, name).not.toHaveBeenCalled();
    }
  });

  it("finishes nothing when the re-read fails", async () => {
    const f = finishFrom(PLAIN, async () => {
      throw new Error("no engine");
    });
    await expect(f.run).resolves.toEqual({ open: true, message: "no engine" });
    expect(f.finishOnboarding).not.toHaveBeenCalled();
    expect(f.importInstalledAgents).not.toHaveBeenCalled();
  });

  it("never confirms the choice or the placeholder without EncryptionChoice", () => {
    expect(canFinishNonChoice("choice", "e1", UNDECIDED)).toBe(false);
    expect(canFinishNonChoice("placeholder", "e1", PLAIN)).toBe(false);
  });
});

describe("Onboarding encryption step", () => {
  it("asks for the choice on an undecided cloud, with no way to skip it", () => {
    const html = step(UNDECIDED);
    expect(html).toContain(CHOICE);
    expect(html).not.toContain(button("Later"));
    expect(html).not.toContain(button("Continue"));
    expect(html).not.toContain(ENCRYPTED_TEXT);
  });

  it("asks for the password on an encrypted cloud", () => {
    const html = step(ENCRYPTED);
    expect(html).toContain(ENCRYPTED_TEXT);
    expect(html).toContain(button("Unlock"));
    expect(html).toContain(button("Later"));
    expect(html).toContain(button("Forgot password?"));
    // The forgotten-password line, visible without a click.
    expect(html).toMatch(/wipe the cloud copy and sync again/);
    expect(html).not.toContain(CHOICE);
    expect(html).not.toContain(PLAIN_TEXT);
  });

  it("tells that the cloud folder is not encrypted", () => {
    const html = step(PLAIN);
    expect(html).toContain(PLAIN_TEXT);
    expect(html).toContain(button("Continue"));
    expect(html).not.toContain(CHOICE);
    expect(html).not.toContain(button("Unlock"));
  });

  it("shows a placeholder until the cloud's settings are merged", () => {
    for (const status of [
      { ...UNDECIDED, joining: true },
      { ...UNDECIDED, settings_merged: false },
    ]) {
      const html = step(status);
      expect(html).toContain('aria-busy="true"');
      expect(html).not.toContain(CHOICE);
      expect(html).not.toContain(button("Confirm"));
    }
  });
});
