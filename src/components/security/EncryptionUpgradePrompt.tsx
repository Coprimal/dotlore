import { useCallback, useEffect, useRef, useState } from "react";

import { loadSensitiveFiles } from "@/components/sensitive/sensitive-files";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { isDemoMode, onDemoModeEnd } from "@/lib/demo";
import {
  encryptionStatus,
  listenCycle,
  listenSession,
  onboardingState,
} from "@/lib/ipc";
import { anotherComputer, computers, thisComputer } from "@/lib/os";
import { useRoots, useTaskLabel, useTrackConfirm } from "@/lib/roots";
import { undecided, type EncryptionStatus } from "@/lib/types";

import { EncryptionChoice } from "./EncryptionChoice";
import { requestUnlock } from "./UnlockDialog";

export type UpgradePromptState = "choice" | "info" | "none";

/**
 * What the prompt shows (plan phase 6, README design rule 11). `choice`: the
 * must-answer choice for an undecided cloud with a Secret file. `info`:
 * another Mac turned encryption on and this Mac holds no key for that epoch;
 * shown once per epoch id. `busy` (a task or track confirmation) only keeps
 * it from opening; `confirming` (its own wipe holds the slot) latches it.
 */
export function upgradePromptState(
  status: EncryptionStatus,
  onboardingPending: boolean,
  hasSecret: boolean,
  seenEpochIds: readonly string[],
  busy: boolean,
  confirming: boolean,
): UpgradePromptState {
  // New installs decide in onboarding, which has its own "encrypted" step.
  if (onboardingPending) return "none";
  // A null choice means "nobody decided" only once settings are merged.
  if (!status.settings_merged || status.joining) return "none";
  if (busy && !confirming) return "none";
  if (status.enabled) {
    // An epoch without an id cannot be remembered as shown.
    if (status.key_cached || status.epoch_id === null) return "none";
    return seenEpochIds.includes(status.epoch_id) ? "none" : "info";
  }
  return undecided(status) && hasSecret ? "choice" : "none";
}

const SEEN_PREFIX = "dotlore.encryptionInfoSeen.";

/** Epoch ids whose "turned on elsewhere" info was already shown. */
export function seenEpochIds(): string[] {
  try {
    const ids: string[] = [];
    for (let i = 0; i < localStorage.length; i++) {
      const key = localStorage.key(i);
      if (key?.startsWith(SEEN_PREFIX)) ids.push(key.slice(SEEN_PREFIX.length));
    }
    return ids;
  } catch {
    return [];
  }
}

/** Remember that the info for `epochId` was shown (also Phase 7's "Later"). */
export function markEpochSeen(epochId: string): void {
  try {
    localStorage.setItem(SEEN_PREFIX + epochId, "1");
  } catch {
    // A lost flag only shows the info again.
  }
}

type Shown = { kind: "choice" | "info"; status: EncryptionStatus } | null;

function TipButton({
  label,
  variant,
  onClick,
}: {
  label: string;
  variant?: "outline";
  onClick: () => void;
}) {
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <Button
            type="button"
            variant={variant}
            aria-label={label}
            onClick={onClick}
          />
        }
      >
        {label}
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  );
}

/**
 * Hosted once in `App`, next to `UnlockDialog`. Re-evaluates on launch, after
 * a refresh or a root's `rev` change, on every `dotlore://session` push, at
 * a daemon cycle's end until the last read is settled with no prompt a cycle
 * could open, and when a task (such as a track) finishes.
 */
export function EncryptionUpgradePrompt({
  initialState = "none",
  initialStatus,
}: {
  /** Test-only: mount open in this state (SSR runs no effects). */
  initialState?: UpgradePromptState;
  /** Test-only: the status `initialState` was decided on. */
  initialStatus?: EncryptionStatus;
}) {
  const { providerDir, roots } = useRoots();
  const taskLabel = useTaskLabel();
  const trackConfirm = useTrackConfirm();
  const busy = taskLabel !== null || trackConfirm !== null;
  const [shown, setShown] = useState<Shown>(() =>
    initialState !== "none" && initialStatus
      ? { kind: initialState, status: initialStatus }
      : null,
  );

  const shownRef = useRef(shown);
  const busyRef = useRef(busy);
  busyRef.current = busy;
  const providerRef = useRef(providerDir);
  providerRef.current = providerDir;
  const confirmingRef = useRef(false);
  /** Latest-wins: a read that a newer one or a close superseded is dropped. */
  const genRef = useRef(0);
  /**
   * Set when a Confirm settles without closing; the next read of the open
   * choice re-pins it, whichever `evaluate` that is.
   */
  const repinRef = useRef(false);
  /**
   * The last read found merged settings, no join or approval waiting, and
   * no prompt that a daemon cycle could open: cycle ends read nothing until
   * another trigger reads again. A cycle event carries no encryption state.
   * Safe only because `Session::sync` (src-tauri/src/state.rs) emits
   * `dotlore://session` whenever `encryption_on`, `unlocked` or `notice`
   * changes, and every session event reads again: if that payload drops one
   * of those fields, a quiet prompt stops seeing remote changes.
   */
  const quietRef = useRef(false);
  // The info dialog focuses itself, not "Later": a focused button opens its
  // tooltip at once.
  const infoRef = useRef<HTMLDivElement>(null);
  /** Bumped when a task ends, since a track may have added a Secret file. */
  const taskSeqRef = useRef(0);
  const revKey = `${providerDir ?? ""}\n${roots
    .map((row) => `${row.slug}:${row.rev ?? ""}`)
    .join("\n")}`;
  const revKeyRef = useRef(revKey);
  revKeyRef.current = revKey;
  const secretRef = useRef<{ key: string; value: Promise<boolean> } | null>(
    null,
  );

  // Keep the last content on screen while the dialog animates closed.
  const lastChoice = useRef<EncryptionStatus | null>(null);
  const lastInfo = useRef<EncryptionStatus | null>(null);
  if (shown?.kind === "choice") lastChoice.current = shown.status;
  if (shown?.kind === "info") lastInfo.current = shown.status;

  const show = useCallback((next: Shown) => {
    shownRef.current = next;
    setShown(next);
  }, []);

  /**
   * Secret files exist; cached until a root's `rev` changes, a task ends or
   * the tour ends. A load that met demo mode is never cached.
   */
  const hasSecret = useCallback((): Promise<boolean> => {
    const key = `${revKeyRef.current}#${taskSeqRef.current}`;
    const cached = secretRef.current;
    if (cached?.key === key) return cached.value;
    const forget = () => {
      if (secretRef.current?.key === key) secretRef.current = null;
    };
    const demoAtStart = isDemoMode();
    const value = loadSensitiveFiles().then(
      ({ projects }) => {
        if (demoAtStart || isDemoMode()) forget();
        return projects.length > 0;
      },
      () => {
        forget();
        return false;
      },
    );
    secretRef.current = { key, value };
    return value;
  }, []);

  const evaluate = useCallback(
    async (fromPush = false): Promise<void> => {
      // Before the generation bump: a skipped push must not drop a read in
      // flight.
      if (fromPush && quietRef.current) return;
      quietRef.current = false;
      const gen = ++genRef.current;
      // Its own Confirm is in flight: hold everything until it settles.
      if (confirmingRef.current) return;
      // The tour: its reads are demo answers. It re-runs when the tour ends.
      if (isDemoMode()) return;
      // No cloud folder: nothing to ask about. A new one changes `revKey`.
      if (shownRef.current === null && providerRef.current === null) return;
      let status: EncryptionStatus;
      let pending: boolean;
      try {
        const [read, onboarding] = await Promise.all([
          encryptionStatus(),
          onboardingState(),
        ]);
        status = read;
        pending = onboarding.pending;
      } catch {
        return;
      }
      if (gen !== genRef.current || confirmingRef.current) return;
      if (isDemoMode()) return;
      const current = shownRef.current;
      const seen = seenEpochIds();

      if (current === null) {
        if (providerRef.current === null) return;
        // Pushes keep reading while one could still open a prompt: until a
        // merge, a join or an approval ends, and while this Mac has no key
        // (a re-key elsewhere may bring a new epoch with no session event).
        // Busy, a Secret file and the tour re-read when they change.
        const steady =
          status.settings_merged &&
          !status.joining &&
          !status.pendingChange &&
          !pending &&
          !(status.enabled && !status.key_cached);
        const next = upgradePromptState(
          status,
          pending,
          true,
          seen,
          busyRef.current,
          false,
        );
        if (next === "none") {
          quietRef.current = steady;
          return;
        }
        // The costly input, only once everything else says `choice`.
        if (next === "choice" && !(await hasSecret())) {
          // A load that failed or met the tour was not kept: retry it.
          if (gen === genRef.current) {
            quietRef.current = steady && secretRef.current !== null;
          }
          return;
        }
        if (gen !== genRef.current || busyRef.current || isDemoMode()) return;
        show({ kind: next, status });
        return;
      }

      // Open: busy never closes it, and the Secret file is not re-checked.
      const settled = status.settings_merged && !status.joining;
      if (current.kind === "choice" && undecided(status)) {
        // Still undecided, even mid-merge: stay. A Confirm refused as
        // "already decided" shows the new state; `EncryptionChoice` resets
        // its form when the pinned epoch or choice changed.
        if (repinRef.current && settled) {
          repinRef.current = false;
          show({ kind: "choice", status });
        }
        return;
      }
      repinRef.current = false;
      // Still encrypted elsewhere: wait for a settled read before changing it.
      const elsewhere = status.enabled && !status.key_cached;
      if (current.kind === "info" && elsewhere && !settled) return;
      const next = upgradePromptState(status, pending, true, seen, false, false);
      if (next === "info") {
        show({ kind: "info", status });
        return;
      }
      show(null);
      // An info that gave way to an undecided cloud may now open the choice.
      if (next === "choice") void evaluate();
    },
    [hasSecret, show],
  );

  /** Close and drop reads started before, so stale status cannot reopen it. */
  const close = useCallback(() => {
    genRef.current++;
    repinRef.current = false;
    show(null);
    void evaluate();
  }, [evaluate, show]);

  const onConfirmingChange = useCallback(
    (confirming: boolean) => {
      confirmingRef.current = confirming;
      // A refusal shows the new state; a success closes through `onDone`.
      if (!confirming) {
        repinRef.current = true;
        void evaluate();
      }
    },
    [evaluate],
  );

  const dismissInfo = useCallback(() => {
    const epochId = shownRef.current?.status.epoch_id;
    if (epochId) markEpochSeen(epochId);
    close();
  }, [close]);

  const unlockNow = useCallback(() => {
    dismissInfo();
    requestUnlock();
  }, [dismissInfo]);

  // Launch, refresh, and a root's `rev` change.
  useEffect(() => {
    void evaluate();
  }, [revKey, evaluate]);

  // A finished task may have tracked a Secret file, or freed the slot.
  const wasBusy = useRef(busy);
  useEffect(() => {
    if (wasBusy.current && !busy) {
      taskSeqRef.current++;
      void evaluate();
    }
    wasBusy.current = busy;
  }, [busy, evaluate]);

  // The tour dropped status and session pushes: drop what may be stale or
  // demo-made, and read again.
  useEffect(
    () =>
      onDemoModeEnd(() => {
        secretRef.current = null;
        void evaluate();
      }),
    [evaluate],
  );

  // `settings_merged` / `joining` change only in a daemon cycle, and an
  // unchanged status is not pushed again: a cycle's end reads only while
  // they may still change the answer.
  useEffect(() => {
    const unCycle = listenCycle((running) => {
      if (!running) void evaluate(true);
    });
    const unSession = listenSession(() => void evaluate());
    return () => {
      void unCycle.then((stop) => stop());
      void unSession.then((stop) => stop());
    };
  }, [evaluate]);

  const choiceStatus = lastChoice.current;
  const infoStatus = lastInfo.current;
  const device = infoStatus?.enabled_by ?? anotherComputer();

  return (
    <>
      {/* Must answer now: no close button, Esc and outside clicks do nothing. */}
      <Dialog open={shown?.kind === "choice"}>
        <DialogContent showCloseButton={false}>
          <DialogHeader>
            <DialogTitle>Encrypt sensitive files?</DialogTitle>
            <DialogDescription>
              {`Choose once for this cloud folder; your other ${computers()} follow this choice. You can change it later in Settings.`}
            </DialogDescription>
          </DialogHeader>
          {choiceStatus !== null && (
            <EncryptionChoice
              status={choiceStatus}
              cloudHasData
              onDone={close}
              onConfirmingChange={onConfirmingChange}
            />
          )}
        </DialogContent>
      </Dialog>
      <Dialog
        open={shown?.kind === "info"}
        onOpenChange={(open) => {
          if (!open) dismissInfo();
        }}
      >
        <DialogContent ref={infoRef} initialFocus={infoRef} showCloseButton={false}>
          <DialogHeader>
            <DialogTitle>Sensitive files are encrypted</DialogTitle>
            <DialogDescription>
              {`Sensitive files in this cloud folder are now encrypted (turned on by ${device}). Enter the password to receive them on ${thisComputer()}.`}
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <TipButton label="Later" variant="outline" onClick={dismissInfo} />
            <TipButton label="Unlock…" onClick={unlockNow} />
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  );
}
