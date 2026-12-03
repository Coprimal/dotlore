import { Loader2 } from "lucide-react";
import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type ComponentProps,
  type ReactNode,
} from "react";

import {
  EncryptionChoice,
  type ConfirmResult,
} from "@/components/security/EncryptionChoice";
import { markEpochSeen } from "@/components/security/EncryptionUpgradePrompt";
import { requestUnlock } from "@/components/security/UnlockDialog";
import { WipeCloudDataAlert } from "@/components/settings/WipeCloudDataAlert";
import { ProviderSetup } from "@/components/setup/ProviderSetup";
import { Button } from "@/components/ui/button";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { errorMessage } from "@/lib/errors";
import {
  encryptionStatus,
  finishOnboarding,
  listenCycle,
  listenSession,
} from "@/lib/ipc";
import { computers, thisComputer } from "@/lib/os";
import { useRoots, useTaskLabel } from "@/lib/roots";
import {
  undecided,
  type EncryptionStatus,
  type OnboardingState,
} from "@/lib/types";

/** A step of the flow, in the order of `STEPS`. */
export type OnboardingStepId = "cloud-folder" | "tour" | "encryption";

/** What a relaunch finds stored. */
export type StoredOnboarding = { providerDir: string | null };

/**
 * The first unfinished step that is stored: no cloud folder yet, or the
 * encryption step once it is set. Steps that store nothing (the tour) are
 * never returned, so a relaunch skips them.
 */
export function onboardingStep(
  stored: StoredOnboarding,
  status: OnboardingState,
): OnboardingStepId | "done" {
  if (!status.pending) return "done";
  return stored.providerDir === null ? "cloud-folder" : "encryption";
}

/**
 * Both App call sites (`applyProvider`, the launch effect) gate the
 * installed-agent import on this: nothing of this Mac is published before
 * the encryption step is answered.
 */
export function shouldImportAgents(state: OnboardingState): boolean {
  return !state.pending;
}

export type FinishDeps = {
  /** Answers the encryption step; `{ open: false }` once it is confirmed. */
  confirm: () => Promise<ConfirmResult>;
  finishOnboarding: () => Promise<unknown>;
  /** Must not reject (App's `importAgentsWhenReady` reports its own errors). */
  importInstalledAgents: () => Promise<unknown>;
};

/**
 * Finish the flow: only after the encryption step is confirmed, mark
 * onboarding done, then import the installed agents. An open result
 * (`BLOCKED`, a refusal, a failed finish) does neither, and the step stays.
 */
export async function runFinish(deps: FinishDeps): Promise<ConfirmResult> {
  const result = await deps.confirm();
  if (result.open) return result;
  try {
    await deps.finishOnboarding();
  } catch (err) {
    return { open: true, message: errorMessage(err, "Could not finish setup") };
  }
  await deps.importInstalledAgents();
  return result;
}

const answered = (): Promise<ConfirmResult> => Promise.resolve({ open: false });

/** The card the encryption step shows for a status. */
export type StepVariant = "placeholder" | "encrypted" | "choice" | "plain";

export function stepVariant(status: EncryptionStatus | null): StepVariant {
  if (status === null || !settled(status)) return "placeholder";
  if (status.enabled) return "encrypted";
  return undecided(status) ? "choice" : "plain";
}

/**
 * Later, Continue and the unlocked auto-finish answer the card that was
 * shown: finish only if a fresh read is settled and still shows that card
 * for the same epoch (the cloud folder may have changed under it).
 */
export function canFinishNonChoice(
  shownVariant: StepVariant,
  shownEpochId: string | null,
  fresh: EncryptionStatus,
): boolean {
  return (
    (shownVariant === "encrypted" || shownVariant === "plain") &&
    stepVariant(fresh) === shownVariant &&
    fresh.epoch_id === shownEpochId
  );
}

/**
 * `runFinish`'s confirm for the non-choice paths: re-read the status and
 * confirm only what `canFinishNonChoice` allows. Otherwise `onChanged` gets
 * the fresh status (the step re-renders it) and the result stays open.
 */
export async function confirmShown(
  shown: EncryptionStatus,
  readStatus: () => Promise<EncryptionStatus>,
  onChanged: (fresh: EncryptionStatus) => void,
): Promise<ConfirmResult> {
  let fresh: EncryptionStatus;
  try {
    fresh = await readStatus();
  } catch (err) {
    return {
      open: true,
      message: errorMessage(err, "Could not check the cloud folder"),
    };
  }
  if (canFinishNonChoice(stepVariant(shown), shown.epoch_id, fresh)) {
    return { open: false };
  }
  onChanged(fresh);
  return { open: true, message: "" };
}

type StepContext = {
  /** Go to the step after this one (Phase 8's tour calls it). */
  next: () => void;
  initialStatus?: EncryptionStatus;
  importAgents?: () => Promise<unknown>;
  onFinished?: () => void;
};

type OnboardingStepDef = {
  id: OnboardingStepId;
  render: (context: StepContext) => ReactNode;
};

/** In order. */
const STEPS: readonly OnboardingStepDef[] = [
  { id: "cloud-folder", render: () => <ProviderSetup /> },
  { id: "tour", render: ({ next }) => <TourStep next={next} /> },
  {
    id: "encryption",
    render: ({ initialStatus, importAgents, onFinished }) => (
      <EncryptionStep
        initialStatus={initialStatus}
        importAgents={importAgents}
        onFinished={onFinished}
      />
    ),
  },
];

export function nextStep(id: OnboardingStepId): OnboardingStepId {
  const index = STEPS.findIndex((step) => step.id === id);
  return STEPS[Math.min(index + 1, STEPS.length - 1)].id;
}

/**
 * The new-install flow, shown by App while `onboarding_state` is pending:
 * cloud folder, the tour, the encryption step, then `finish_onboarding` and the
 * installed-agent import.
 */
export function Onboarding({
  initialStep,
  initialStatus,
  importAgents,
  onFinished,
}: {
  /** Test-only: mount on this step (SSR runs no effects). */
  initialStep?: OnboardingStepId;
  /** Test-only: the encryption step's `encryption_status`. */
  initialStatus?: EncryptionStatus;
  /** App's installed-agent import, run once the flow is finished. */
  importAgents?: () => Promise<unknown>;
  /** Called after `finish_onboarding` and the import; App shows the window. */
  onFinished?: () => void;
}) {
  const { providerDir } = useRoots();
  const [current, setCurrent] = useState<OnboardingStepId>(() => {
    if (initialStep) return initialStep;
    const step = onboardingStep({ providerDir }, { pending: true });
    return step === "done" ? "encryption" : step;
  });

  // `ProviderChooser` sets the folder through `applyProvider`.
  if (current === "cloud-folder" && providerDir !== null) {
    setCurrent(nextStep(current));
  }

  const step = STEPS.find((item) => item.id === current) ?? STEPS[0];
  return step.render({
    next: () => setCurrent(nextStep(current)),
    initialStatus,
    importAgents,
    onFinished,
  });
}

function settled(status: EncryptionStatus): boolean {
  return status.settings_merged && !status.joining;
}

/** Once a variant shows, an unsettled read never swaps it for the placeholder. */
function keepShown(
  current: EncryptionStatus | null,
  next: EncryptionStatus,
): EncryptionStatus {
  if (settled(next) || current === null || !settled(current)) return next;
  return current;
}

function TipButton({
  label,
  ...props
}: { label: string } & Omit<ComponentProps<typeof Button>, "children">) {
  return (
    <Tooltip>
      <TooltipTrigger
        render={<Button type="button" aria-label={label} {...props} />}
      >
        {label}
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  );
}

function StepCard({
  title,
  description,
  children,
  busy,
}: {
  title: ReactNode;
  description: ReactNode;
  children: ReactNode;
  busy?: boolean;
}) {
  return (
    <div className="flex h-full overflow-y-auto px-6 py-6">
      <div
        aria-busy={busy ? "true" : undefined}
        className="m-auto flex w-full max-w-[420px] flex-col gap-6 rounded-4xl bg-card p-6 ring-1 ring-foreground/5"
      >
        <div className="flex flex-col gap-1.5">
          <h1 className="font-heading text-base font-medium text-foreground">
            {title}
          </h1>
          <p className="text-sm text-muted-foreground">{description}</p>
        </div>
        {children}
      </div>
    </div>
  );
}

/** Its spinner fades in only after ~150 ms, so a fast read does not flash it. */
function DelayedSpinner() {
  return (
    // Two elements: `animate-spin` and `appear-delayed` both set `animation`.
    <span
      aria-hidden
      className="inline-flex appear-delayed"
    >
      <Loader2 className="size-4 animate-spin text-muted-foreground" />
    </span>
  );
}

function Placeholder() {
  return (
    <div
      role="status"
      aria-label="Checking the cloud folder"
      aria-busy="true"
      className="flex h-full overflow-y-auto px-6 py-6"
    >
      <div className="m-auto flex w-full max-w-[420px] flex-col gap-6 rounded-4xl bg-card p-6 ring-1 ring-foreground/5">
        <div className="flex items-center justify-between gap-2">
          <div className="h-5 w-1/2 rounded-2xl bg-muted motion-safe:animate-pulse" />
          <DelayedSpinner />
        </div>
        <div className="flex flex-col gap-2">
          <div className="h-3.5 w-full rounded-2xl bg-muted motion-safe:animate-pulse" />
          <div className="h-3.5 w-4/5 rounded-2xl bg-muted motion-safe:animate-pulse" />
        </div>
        <div className="h-16 rounded-2xl bg-muted motion-safe:animate-pulse" />
      </div>
    </div>
  );
}

/**
 * Asks App to show the tour once `applyProvider`'s chain has settled. App
 * then draws the demo window instead of this flow; when the tour ends, the
 * flow mounts again and `onboardingStep` resumes it at the encryption step.
 * Without App's `startTour` (a fixture), or when App refuses to start it,
 * the step is skipped.
 */
function TourStep({ next }: { next: () => void }) {
  const { loadingRoots, startTour } = useRoots();
  const started = useRef(false);

  useEffect(() => {
    if (loadingRoots || started.current) return;
    started.current = true;
    if (!startTour?.()) next();
  }, [loadingRoots, startTour, next]);

  return <Placeholder />;
}

function EncryptionStep({
  initialStatus,
  importAgents,
  onFinished,
}: {
  initialStatus?: EncryptionStatus;
  importAgents?: () => Promise<unknown>;
  onFinished?: () => void;
}) {
  const { roots } = useRoots();
  const taskLabel = useTaskLabel();
  const [status, setStatus] = useState<EncryptionStatus | null>(
    initialStatus ?? null,
  );
  /** The latest read is settled; `status` may still show an older one. */
  const [latestSettled, setLatestSettled] = useState(
    () => initialStatus !== undefined && settled(initialStatus),
  );
  const [choiceDone, setChoiceDone] = useState(false);
  const [finishing, setFinishing] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const [forgotOpen, setForgotOpen] = useState(false);
  /** Its own Confirm runs: hold reads, so the choice is not swapped out. */
  const confirmingRef = useRef(false);
  /** Single flight: a click and the unlocked auto-finish never import twice. */
  const finishingRef = useRef(false);
  const autoFinishedRef = useRef(false);
  /** Latest-wins reads. */
  const genRef = useRef(0);

  const read = useCallback(async (): Promise<void> => {
    const gen = ++genRef.current;
    if (confirmingRef.current) return;
    let next: EncryptionStatus;
    try {
      next = await encryptionStatus();
    } catch {
      return;
    }
    if (gen !== genRef.current || confirmingRef.current) return;
    setStatus((current) => keepShown(current, next));
    setLatestSettled(settled(next));
  }, []);

  // `joining` / `settings_merged` change only in a daemon cycle, and an
  // unchanged status is not pushed again: read at each cycle's end.
  // Unlocking pushes a session event.
  useEffect(() => {
    void read();
    const unCycle = listenCycle((running) => {
      if (!running) void read();
    });
    const unSession = listenSession(() => void read());
    return () => {
      void unCycle.then((stop) => stop());
      void unSession.then((stop) => stop());
    };
  }, [read]);

  const onChanged = useCallback((fresh: EncryptionStatus) => {
    // Shown as it is now: its variant, or the placeholder while unsettled.
    setStatus(fresh);
    setLatestSettled(settled(fresh));
    autoFinishedRef.current = false;
  }, []);

  /**
   * `shown`: the card Later / Continue / the auto-finish answer, re-checked
   * first; `null`: EncryptionChoice already confirmed the step.
   */
  const complete = useCallback(
    async (shown: EncryptionStatus | null): Promise<void> => {
      if (finishingRef.current) return;
      finishingRef.current = true;
      setFinishing(true);
      setMessage(null);
      const result = await runFinish({
        confirm:
          shown === null
            ? answered
            : () => confirmShown(shown, encryptionStatus, onChanged),
        finishOnboarding,
        importInstalledAgents: importAgents ?? (() => Promise.resolve()),
      });
      finishingRef.current = false;
      setFinishing(false);
      if (result.open) {
        // No message when the cloud changed: the step shows the new state.
        setMessage(result.message || null);
        return;
      }
      onFinished?.();
    },
    [importAgents, onFinished, onChanged],
  );

  // A newer read is unsettled, or a task (a cloud folder switch) runs: the
  // card may be stale, so it answers nothing until it is current again.
  const stale = !latestSettled || taskLabel !== null;

  // Unlocked (the dialog, the forgot-password wipe, or a cached key): the
  // step is answered. Not while a task (that wipe) holds the slot: its dialog
  // stays mounted, and the import would be refused.
  const unlockedHere =
    status !== null &&
    settled(status) &&
    status.enabled &&
    status.unlocked &&
    !stale;

  useEffect(() => {
    if (!unlockedHere || autoFinishedRef.current) return;
    autoFinishedRef.current = true;
    void complete(status);
  }, [unlockedHere, complete, status]);

  const onConfirmingChange = useCallback(
    (confirming: boolean) => {
      confirmingRef.current = confirming;
      // A refusal re-pins the choice to the new state.
      if (!confirming) void read();
    },
    [read],
  );

  const errorLine = message !== null && (
    <p role="alert" className="text-xs text-destructive">
      {message}
    </p>
  );

  if (choiceDone || unlockedHere || finishing) {
    return (
      <StepCard
        title="Finishing setup"
        description={`Dotlore now adds the AI tools installed on ${thisComputer()}.`}
        busy={finishing}
      >
        {errorLine}
        <div className="flex justify-end">
          {finishing || message === null ? (
            <DelayedSpinner />
          ) : (
            <TipButton
              label="Try again"
              onClick={() => void complete(choiceDone ? null : status)}
            />
          )}
        </div>
      </StepCard>
    );
  }

  if (status === null || !settled(status)) return <Placeholder />;

  if (status.enabled) {
    const later = () => {
      if (status.epoch_id !== null) markEpochSeen(status.epoch_id);
      void complete(status);
    };
    return (
      <StepCard
        title="Sensitive files are encrypted"
        description={`This cloud folder is encrypted. Enter the password to receive sensitive files on ${thisComputer()}.`}
      >
        <div className="flex flex-col items-start gap-1 text-xs text-muted-foreground">
          <p>
            {`If you forgot the password, the only fix is to wipe the cloud copy and sync again from your ${computers()}. Files on your ${computers()} are not touched by a wipe.`}
          </p>
          <TipButton
            label="Forgot password?"
            variant="link"
            size="sm"
            className="h-auto px-0 text-xs"
            disabled={finishing || stale}
            onClick={() => setForgotOpen(true)}
          />
        </div>
        {errorLine}
        <div className="flex justify-end gap-2">
          <TipButton
            label="Later"
            variant="outline"
            disabled={finishing || stale}
            onClick={later}
          />
          <TipButton
            label="Unlock"
            disabled={finishing || stale}
            onClick={requestUnlock}
          />
        </div>
        <WipeCloudDataAlert
          open={forgotOpen}
          onOpenChange={setForgotOpen}
          initialEncrypt
          compareAndSet={false}
        />
      </StepCard>
    );
  }

  if (undecided(status)) {
    return (
      <StepCard
        title="Encrypt sensitive files?"
        description={`Choose once for this cloud folder; your other ${computers()} follow this choice. You can change it later in Settings.`}
      >
        <EncryptionChoice
          status={status}
          cloudHasData={status.cloud_has_peer_data || roots.length > 0}
          onDone={() => {
            // EncryptionChoice already ran `runConfirm`: the step is answered.
            setChoiceDone(true);
            void complete(null);
          }}
          onConfirmingChange={onConfirmingChange}
        />
      </StepCard>
    );
  }

  return (
    <StepCard
      title="Sensitive files are not encrypted"
      description="Sensitive files in this cloud folder are not encrypted. You can change it in Settings."
    >
      {errorLine}
      <div className="flex justify-end">
        <TipButton
          label="Continue"
          disabled={finishing || stale}
          onClick={() => void complete(status)}
        />
      </div>
    </StepCard>
  );
}
