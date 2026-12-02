import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import { TooltipProvider } from "@/components/ui/tooltip";
import { BLOCKED, type WipeReport } from "@/lib/ipc";
import {
  emptyRootsState,
  RootsContext,
  type RootsContextValue,
} from "@/lib/roots";
import type { EncryptionStatus } from "@/lib/types";

import {
  CHANGED_MESSAGE,
  confirmEnabled,
  EncryptionChoice,
  runConfirm,
  seenChanged,
  type ChoiceForm,
} from "./EncryptionChoice";

// Shapes assumed for task 6.2 (`EncryptionChoice.tsx`):
// - `ChoiceForm = PasswordForm & { option: "encrypt" | "plain" }` — the
//   selected radio card plus the password fields (`PasswordForm` from
//   `WipeCloudDataAlert`). `confirmEnabled(form)`: "plain" needs no password;
//   "encrypt" needs `passwordGate(form).ok`.
// - `runConfirm(deps, form)` with `deps = { wipeCloudData, setEncryptionChoice,
//   seen }`: the two ipc functions (injected) and the `WipeSeen` the dialog was
//   opened with. Resolves `{ open: false }` once done, `{ open: true, message }`
//   when the dialog must stay open. The engine records `encrypted` itself when
//   the wipe joins the new epoch (engine.rs), so Encrypt never calls
//   `setEncryptionChoice`.
// - `<EncryptionChoice status cloudHasData onDone />`: `status` gives `seen`
//   and `outdated_devices`; Encrypt is selected when it mounts.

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

const CHECKED = /checked=""|aria-checked="true"/g;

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

const GOOD = "correct horse"; // 13 characters

const SEEN = { epoch_id: "e1", choice: "encrypted" } as const;

function deps(wipe: WipeReport | typeof BLOCKED) {
  return {
    wipeCloudData: vi.fn(async () => wipe),
    setEncryptionChoice: vi.fn(async () => {}),
    seen: SEEN,
  };
}

describe("EncryptionChoice", () => {
  it("preselects Encrypt and says what a forgotten password costs", () => {
    const html = render(
      <EncryptionChoice status={UNDECIDED} cloudHasData onDone={() => {}} />,
    );
    expect(html).toContain("Encrypt sensitive files (recommended)");
    expect(html).toContain("Keep unencrypted");
    // One checked radio, and the warning only Encrypt shows.
    expect(html.match(CHECKED)).toHaveLength(1);
    expect(html).toContain(
      "If you forget this password, the only fix is to wipe the cloud copy and sync again from your Macs. Files on your Macs are not touched by a wipe.",
    );
  });
});

describe("confirmEnabled", () => {
  it("lets Encrypt confirm only with two matching 10-character passwords and the box ticked", () => {
    const encrypt = (password: string, confirm: string, understood: boolean) =>
      ({ option: "encrypt", password, confirm, understood }) as ChoiceForm;
    const cases: [string, ChoiceForm, boolean][] = [
      ["exactly 10 characters", encrypt("0123456789", "0123456789", true), true],
      ["9 characters", encrypt("012345678", "012345678", true), false],
      ["mismatch", encrypt(GOOD, `${GOOD}!`, true), false],
      ["not ticked", encrypt(GOOD, GOOD, false), false],
      [
        "keep unencrypted needs no password",
        { option: "plain", password: "", confirm: "", understood: false },
        true,
      ],
    ];
    for (const [name, form, want] of cases) {
      expect(confirmEnabled(form), name).toBe(want);
    }
  });
});

describe("runConfirm", () => {
  it("records plain for Keep unencrypted and never wipes", async () => {
    const d = deps(BLOCKED);
    const form: ChoiceForm = {
      option: "plain",
      password: "",
      confirm: "",
      understood: false,
    };
    await expect(runConfirm(d, form)).resolves.toEqual({ open: false });
    expect(d.setEncryptionChoice).toHaveBeenCalledExactlyOnceWith(
      "plain",
      SEEN,
    );
    expect(d.wipeCloudData).not.toHaveBeenCalled();
  });

  it("wipes encrypted with the password and the state the dialog saw", async () => {
    const d = deps({ readded: [], failed: [], key_wrap_published: true });
    const form: ChoiceForm = {
      option: "encrypt",
      password: GOOD,
      confirm: GOOD,
      understood: true,
    };
    await expect(runConfirm(d, form)).resolves.toEqual({ open: false });
    expect(d.wipeCloudData).toHaveBeenCalledExactlyOnceWith({
      encrypt: true,
      password: GOOD,
      seen: { epoch_id: "e1", choice: "encrypted" },
    });
    expect(d.setEncryptionChoice).not.toHaveBeenCalled();
  });

  it("shows the new state instead of an error when the cloud moved", async () => {
    const d = deps(BLOCKED);
    d.setEncryptionChoice.mockRejectedValue(
      "already decided on another Mac: the cloud folder changed since this dialog opened",
    );
    const form: ChoiceForm = {
      option: "plain",
      password: "",
      confirm: "",
      understood: false,
    };
    await expect(runConfirm(d, form)).resolves.toEqual({
      open: true,
      message: CHANGED_MESSAGE,
    });
  });

  it("stays open and records nothing when another task holds the slot", async () => {
    const d = deps(BLOCKED);
    const form: ChoiceForm = {
      option: "encrypt",
      password: GOOD,
      confirm: GOOD,
      understood: true,
    };
    await expect(runConfirm(d, form)).resolves.toEqual({
      open: true,
      message: "Wait for the current task to finish, then confirm again",
    });
    expect(d.wipeCloudData).toHaveBeenCalledOnce();
    expect(d.setEncryptionChoice).not.toHaveBeenCalled();
  });
});

describe("seenChanged", () => {
  it("resets the form only when the pinned epoch or choice moved", () => {
    const pinned = { epoch_id: "e1", choice: null };
    expect(seenChanged(pinned, { epoch_id: "e1", choice: null })).toBe(false);
    expect(seenChanged(pinned, { epoch_id: "e2", choice: null })).toBe(true);
    expect(seenChanged(pinned, { epoch_id: "e1", choice: "encrypted" })).toBe(
      true,
    );
  });
});
