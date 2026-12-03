import { ChevronDown } from "lucide-react";
import {
  useCallback,
  useEffect,
  useState,
  type ComponentProps,
  type ReactNode,
} from "react";

import { UnlockDialog } from "@/components/security/UnlockDialog";
import {
  passwordGate,
  PasswordFields,
  PasswordInput,
  WipeCloudDataAlert,
  type PasswordForm,
} from "@/components/settings/WipeCloudDataAlert";
import {
  AlertDialog,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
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
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { errorMessage } from "@/lib/errors";
import {
  changePassword,
  confirmDowngrade,
  dismissEncryptionNotice,
  encryptionStatus,
  listenCycle,
  listenSession,
  lock,
  reportError,
  setEncryptionChoice,
  setLockPolicy,
} from "@/lib/ipc";
import { computer, computers, thisComputer } from "@/lib/os";
import { useRoots, useTaskLabel } from "@/lib/roots";
import { relativeTime } from "@/lib/time";
import {
  cloudChangedNotice,
  undecided,
  type EncryptionStatus,
  type LockPolicy,
  type PendingFrom,
  type SessionPayload,
} from "@/lib/types";

/**
 * `encryption_status`, read on mount and again at the end of every daemon
 * cycle (an unchanged `dotlore://status` is not sent again) and on every
 * `dotlore://session` push. `null` until the first read lands.
 */
export function useEncryptionStatus(): [EncryptionStatus | null, () => void] {
  const [status, setStatus] = useState<EncryptionStatus | null>(null);

  const refresh = useCallback(() => {
    void encryptionStatus()
      .then(setStatus)
      .catch(() => {
        // Keep the last known status.
      });
  }, []);

  useEffect(() => {
    refresh();
    const unCycle = listenCycle((running) => {
      if (!running) refresh();
    });
    const unSession = listenSession(() => refresh());
    return () => {
      void unCycle.then((fn) => fn());
      void unSession.then((fn) => fn());
    };
  }, [refresh]);

  return [status, refresh];
}

/**
 * Encryption on/off and the lock state, for always-mounted UI: one
 * `encryption_status` read once the listener is up, then only
 * `dotlore://session` pushes (no home lock per status push). `null` until
 * either answers.
 */
export function useEncryptionSession(): SessionPayload | null {
  const [session, setSession] = useState<SessionPayload | null>(null);

  useEffect(() => {
    let live = true;
    const unlisten = listenSession((payload) => {
      if (live) setSession(payload);
    });
    void unlisten
      .then(() => encryptionStatus())
      .then((status) => {
        if (!live) return;
        // A session push that already landed is newer than this read.
        setSession(
          (prev) =>
            prev ?? {
              encryption_on: status.enabled,
              unlocked: status.unlocked,
              notice: status.notice,
            },
        );
      })
      .catch(() => {});
    return () => {
      live = false;
      void unlisten.then((stop) => stop());
    };
  }, []);

  return session;
}

/**
 * The selected option (README design rule 11): the joined epoch's format
 * first, then the synced choice; `null` while undecided.
 */
export function selectedOption(
  status: EncryptionStatus,
): "encrypt" | "plain" | null {
  if (status.enabled) return "encrypt";
  if (undecided(status)) return null;
  return "plain";
}

/**
 * What picking `option` does (plan 5.3): plain or undecided → Encrypt opens a
 * checked Wipe; encrypted → Don't encrypt opens an unchecked (plain) Wipe;
 * undecided → Don't encrypt only records `plain`, the cloud is already plain.
 */
export function choiceAction(
  status: EncryptionStatus,
  option: "encrypt" | "plain",
): "wipe-encrypt" | "wipe-plain" | "set-plain" | "none" {
  if (option === selectedOption(status)) return "none";
  if (option === "encrypt") return "wipe-encrypt";
  return status.enabled ? "wipe-plain" : "set-plain";
}

const POLICY_LABELS: Record<LockPolicy["kind"], string> = {
  until_quit: "Until app quits",
  on_screen_lock: "On screen lock or sleep",
  idle_minutes: "After N minutes idle",
};

const DEFAULT_IDLE_MINUTES = 15;

/** What another Mac changed, waiting for this Mac (R1); same meaning as `PendingChange::message`. */
const PENDING_NOTICES: Record<"rekey" | "downgrade", string> = {
  rekey:
    `Another ${computer()} changed the encryption password. Sync is paused on ${thisComputer()} until you enter the new password.`,
  downgrade:
    `Another ${computer()} turned encryption off. Sync is paused on ${thisComputer()} until you confirm. Sensitive files are then stored readable in the cloud folder.`,
};

const APPROVE_LABEL = "Unlock with the new password…";
const DOWNGRADE_LABEL = `Turn encryption off on ${thisComputer()}`;
const ESCAPE_WIPE_LABEL = "Wipe cloud data…";

/** What the user types to confirm a downgrade. */
const DOWNGRADE_PHRASE = "turn off";

/** Whether `typed` is the downgrade phrase (trimmed, any case). */
export function downgradeConfirmed(typed: string): boolean {
  return typed.trim().toLowerCase() === DOWNGRADE_PHRASE;
}

/**
 * The waiting epoch's own claim of where it comes from. Always "claims":
 * anyone who can write to the cloud folder can put any name and time there.
 * A claim naming this Mac is false: this Mac never waits for its own change.
 */
function pendingClaim(from: PendingFrom | null | undefined): string {
  const thisMac = from?.claimsThisMac === true;
  const name = thisMac ? thisComputer() : (from?.name ?? `an unknown ${computer()}`);
  const at = from?.created_at ?? null;
  const when = at === null ? null : relativeTime(at, new Date());
  const lower = when === "Just now" ? "just now" : when;
  const claim = `Claims to come from ${name}${lower === null ? "" : `, ${lower}`}`;
  return thisMac ? `${claim}, which did not make this change.` : `${claim}.`;
}

function TipButton({
  label,
  children,
  ...props
}: {
  label: string;
  children: ReactNode;
} & Omit<ComponentProps<typeof Button>, "children">) {
  return (
    <Tooltip>
      <TooltipTrigger render={<Button aria-label={label} {...props} />}>
        {children}
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  );
}

/** Settings › Encryption: the choice, the lock and the password. */
export function EncryptionSettings() {
  const { providerDir, locked, setBanner } = useRoots();
  const running = useTaskLabel() !== null;
  const [status, refresh] = useEncryptionStatus();
  const [wipeOpen, setWipeOpen] = useState(false);
  const [wipeEncrypt, setWipeEncrypt] = useState(true);
  const [changeOpen, setChangeOpen] = useState(false);
  const [changeKey, setChangeKey] = useState(0);
  const [approveOpen, setApproveOpen] = useState(false);
  const [downgradeOpen, setDowngradeOpen] = useState(false);

  if (providerDir === null) {
    return (
      <p className="text-xs text-muted-foreground">
        Choose a cloud folder to set up encryption.
      </p>
    );
  }

  if (status === null) {
    return (
      <p className="text-xs text-muted-foreground">Loading encryption status…</p>
    );
  }

  // A waiting change keeps `joining` true: the notice says why, not "Reading".
  const pending = status.pendingChange ?? null;
  const reading =
    pending === null && (!status.settings_merged || status.joining);
  const selected = selectedOption(status);
  const choiceDisabled = reading || pending !== null || locked || running;

  function choose(option: "encrypt" | "plain") {
    if (status === null || choiceDisabled) return;
    const action = choiceAction(status, option);
    if (action === "wipe-encrypt" || action === "wipe-plain") {
      setWipeEncrypt(action === "wipe-encrypt");
      setWipeOpen(true);
    } else if (action === "set-plain") {
      void setEncryptionChoice("plain", {
        epoch_id: status.epoch_id,
        choice: status.choice,
      })
        .catch((err: unknown) => {
          // `run()` already reported it, except for a cloud that moved:
          // say so, and `refresh` shows the new state.
          const notice = cloudChangedNotice(err);
          if (notice !== null) setBanner(notice);
        })
        .finally(refresh);
    }
  }

  return (
    <div className="flex flex-col divide-y divide-border/60 *:py-4 *:first:pt-0 *:last:pb-0">
      {pending !== null && (
        <section>
          <div className="flex flex-col items-start gap-3 rounded-2xl bg-muted/40 p-3 ring-1 ring-foreground/5">
            <p className="text-xs text-size-warning">
              {PENDING_NOTICES[pending]}
            </p>
            <p className="text-xs text-muted-foreground">
              {pendingClaim(status.pendingFrom)}
            </p>
            <p className="text-xs text-muted-foreground">
              Did not make this change? Leave it waiting, and wipe the cloud
              data to set your own password again.
            </p>
            <div className="flex flex-wrap items-center gap-2">
              {pending === "rekey" ? (
                <TipButton
                  label={APPROVE_LABEL}
                  size="sm"
                  onClick={() => setApproveOpen(true)}
                >
                  {APPROVE_LABEL}
                </TipButton>
              ) : (
                <TipButton
                  label={DOWNGRADE_LABEL}
                  variant="outline"
                  size="sm"
                  onClick={() => setDowngradeOpen(true)}
                >
                  {DOWNGRADE_LABEL}
                </TipButton>
              )}
              <TipButton
                label={ESCAPE_WIPE_LABEL}
                variant="outline"
                size="sm"
                className="text-destructive hover:text-destructive"
                disabled={locked || running}
                onClick={() => {
                  setWipeEncrypt(true);
                  setWipeOpen(true);
                }}
              >
                {ESCAPE_WIPE_LABEL}
              </TipButton>
            </div>
          </div>
        </section>
      )}
      {status.notice !== null && (
        <section>
          <div className="flex items-start justify-between gap-3 rounded-2xl bg-muted/40 p-3 ring-1 ring-foreground/5">
            <p className="text-xs text-size-warning">{status.notice}</p>
            <TipButton
              label="Dismiss notice"
              variant="outline"
              size="xs"
              className="shrink-0"
              onClick={() => {
                void dismissEncryptionNotice()
                  .catch(() => {})
                  .finally(refresh);
              }}
            >
              Dismiss
            </TipButton>
          </div>
        </section>
      )}
      <section className="flex flex-col gap-3">
        <h3 className="text-label text-muted-foreground">Cloud encryption</h3>
        <p className="text-xs text-muted-foreground">
          {status.enabled
            ? `Sensitive files are encrypted in the cloud folder. ${
                status.unlocked ? `Unlocked on ${thisComputer()}.` : `Locked on ${thisComputer()}.`
              }`
            : "Sensitive files are stored readable in the cloud folder."}
        </p>
        <div
          role="radiogroup"
          aria-label="Cloud encryption"
          className="flex flex-col gap-2"
        >
          <label className="flex items-start gap-2 text-sm">
            <input
              type="radio"
              name="encryption-choice"
              checked={selected === "encrypt"}
              disabled={choiceDisabled}
              onChange={() => choose("encrypt")}
              className="mt-1 size-3.5 accent-primary"
            />
            <span className="flex flex-col">
              Encrypt sensitive files (recommended)
              <span className="text-xs text-muted-foreground">
                {`Only your ${computers()}, with the password, can read them.`}
              </span>
            </span>
          </label>
          <label className="flex items-start gap-2 text-sm">
            <input
              type="radio"
              name="encryption-choice"
              checked={selected === "plain"}
              disabled={choiceDisabled}
              onChange={() => choose("plain")}
              className="mt-1 size-3.5 accent-primary"
            />
            <span className="flex flex-col">
              Don't encrypt
              <span className="text-xs text-muted-foreground">
                The cloud copy stays readable.
              </span>
            </span>
          </label>
        </div>
        {reading ? (
          <p className="text-xs text-muted-foreground">
            Reading the cloud folder…
          </p>
        ) : (
          selected === null && (
            <p className="text-xs text-size-warning">
              Not decided yet — Encrypt is recommended
            </p>
          )
        )}
        <p className="text-xs text-muted-foreground">
          Forgot the password? The only fix is to wipe the cloud copy and sync
          again.
        </p>
      </section>
      {status.enabled && (
        <section className="flex flex-col gap-3">
          <LockPolicyRow
            policy={status.policy}
            disabled={locked}
            onSaved={refresh}
          />
          <div className="flex flex-wrap items-center gap-2">
            <TipButton
              label="Lock now"
              variant="outline"
              size="sm"
              disabled={!status.unlocked}
              onClick={() => {
                void lock()
                  .catch((err: unknown) => {
                    reportError(errorMessage(err, "Could not lock"));
                  })
                  .finally(refresh);
              }}
            >
              Lock now
            </TipButton>
            <TipButton
              label="Change password…"
              variant="outline"
              size="sm"
              disabled={locked || pending !== null}
              onClick={() => {
                setChangeKey((key) => key + 1);
                setChangeOpen(true);
              }}
            >
              Change password…
            </TipButton>
          </div>
        </section>
      )}
      <WipeCloudDataAlert
        open={wipeOpen}
        onOpenChange={(open) => {
          setWipeOpen(open);
          if (!open) refresh();
        }}
        initialEncrypt={wipeEncrypt}
        compareAndSet
      />
      <ChangePasswordDialog
        key={changeKey}
        open={changeOpen}
        onOpenChange={setChangeOpen}
      />
      <UnlockDialog
        mode="approve"
        open={approveOpen}
        onOpenChange={(open) => {
          setApproveOpen(open);
          if (!open) refresh();
        }}
      />
      <ConfirmDowngradeAlert
        from={status.pendingFrom}
        open={downgradeOpen}
        onOpenChange={(open) => {
          setDowngradeOpen(open);
          if (!open) refresh();
        }}
      />
    </div>
  );
}

/**
 * Confirm another Mac's switch to no encryption (R1): shows the change's
 * claimed source, and enables only once [`DOWNGRADE_PHRASE`] is typed.
 * Stays open on an error.
 */
function ConfirmDowngradeAlert({
  from,
  open,
  onOpenChange,
}: {
  from: PendingFrom | null | undefined;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [typed, setTyped] = useState("");
  const confirmed = downgradeConfirmed(typed);

  async function confirm() {
    if (busy || !confirmed) return;
    setBusy(true);
    setError(null);
    try {
      await confirmDowngrade();
      setTyped("");
      onOpenChange(false);
    } catch (err) {
      setError(errorMessage(err, "Could not turn encryption off"));
    } finally {
      setBusy(false);
    }
  }

  return (
    <AlertDialog
      open={open}
      onOpenChange={(next) => {
        if (!next) {
          setError(null);
          setTyped("");
        }
        onOpenChange(next);
      }}
    >
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>{`Turn encryption off on ${thisComputer()}?`}</AlertDialogTitle>
          <AlertDialogDescription>
            {`Another ${computer()} turned encryption off. Dotlore then syncs sensitive files readable through the cloud folder, from ${thisComputer()} too.`}
          </AlertDialogDescription>
        </AlertDialogHeader>
        <div className="flex flex-col gap-2">
          <p className="text-xs text-muted-foreground">{pendingClaim(from)}</p>
          <label htmlFor="downgrade-phrase" className="text-xs">
            Type "{DOWNGRADE_PHRASE}" to confirm
          </label>
          <Input
            id="downgrade-phrase"
            autoComplete="off"
            spellCheck={false}
            value={typed}
            disabled={busy}
            onChange={(event) => {
              setTyped(event.target.value);
              setError(null);
            }}
          />
        </div>
        {error !== null && <p className="text-xs text-destructive">{error}</p>}
        <AlertDialogFooter>
          <Tooltip>
            <TooltipTrigger
              render={<AlertDialogCancel aria-label="Cancel" disabled={busy} />}
            >
              Cancel
            </TooltipTrigger>
            <TooltipContent>Cancel</TooltipContent>
          </Tooltip>
          <TipButton
            label="Turn encryption off"
            variant="destructive"
            disabled={busy || !confirmed}
            onClick={() => {
              void confirm();
            }}
          >
            Turn encryption off
          </TipButton>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}

function LockPolicyRow({
  policy,
  disabled,
  onSaved,
}: {
  policy: LockPolicy;
  disabled: boolean;
  onSaved: () => void;
}) {
  const [menuOpen, setMenuOpen] = useState(false);
  const minutes =
    policy.kind === "idle_minutes" ? policy.minutes : DEFAULT_IDLE_MINUTES;

  function save(next: LockPolicy) {
    void setLockPolicy(next)
      .catch(() => {
        // `run()` already reported it.
      })
      .finally(onSaved);
  }

  return (
    <div className="flex flex-wrap items-center justify-between gap-3">
      <span className="text-sm">Lock again</span>
      <div className="flex items-center gap-1.5">
        {policy.kind === "idle_minutes" && (
          <>
            <Input
              key={policy.minutes}
              id="lock-idle-minutes"
              type="number"
              min={1}
              max={1440}
              step={1}
              className="w-20"
              aria-label="Minutes idle"
              defaultValue={policy.minutes}
              disabled={disabled}
              onBlur={(event) => {
                const next = Math.round(Number(event.target.value));
                if (!Number.isFinite(next) || next < 1 || next > 1440) {
                  event.target.value = String(policy.minutes);
                  return;
                }
                if (next !== policy.minutes) {
                  save({ kind: "idle_minutes", minutes: next });
                }
              }}
            />
            <span className="text-xs text-muted-foreground">min</span>
          </>
        )}
        <DropdownMenu open={menuOpen} onOpenChange={setMenuOpen}>
          <Tooltip disabled={menuOpen}>
            <TooltipTrigger
              render={
                <DropdownMenuTrigger
                  render={
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      disabled={disabled}
                      className="shrink-0 text-xs"
                      aria-label="When to lock again"
                    />
                  }
                />
              }
            >
              {POLICY_LABELS[policy.kind]}
              <ChevronDown aria-hidden />
            </TooltipTrigger>
            <TooltipContent>When to lock again</TooltipContent>
          </Tooltip>
          <DropdownMenuContent>
            <DropdownMenuRadioGroup
              value={policy.kind}
              onValueChange={(kind: LockPolicy["kind"]) => {
                if (kind === policy.kind) return;
                save(
                  kind === "idle_minutes"
                    ? { kind, minutes }
                    : { kind },
                );
              }}
            >
              {(Object.keys(POLICY_LABELS) as LockPolicy["kind"][]).map(
                (kind) => (
                  <DropdownMenuRadioItem key={kind} value={kind} closeOnClick>
                    {POLICY_LABELS[kind]}
                  </DropdownMenuRadioItem>
                ),
              )}
            </DropdownMenuRadioGroup>
          </DropdownMenuContent>
        </DropdownMenu>
      </div>
    </div>
  );
}

const EMPTY_FORM: PasswordForm = { password: "", confirm: "", understood: false };

/** Remounted (new `key`) on every open, so it always starts empty. */
function ChangePasswordDialog({
  open,
  onOpenChange,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const [old, setOld] = useState("");
  const [form, setForm] = useState<PasswordForm>(EMPTY_FORM);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const gate = passwordGate(form);
  const ready = old.length > 0 && gate.ok && !saving;

  /** Every close (Cancel, Escape, success) drops the typed passwords. */
  function close() {
    setOld("");
    setForm(EMPTY_FORM);
    setError(null);
    onOpenChange(false);
  }

  async function submit() {
    if (!ready) return;
    setSaving(true);
    setError(null);
    try {
      await changePassword(old, form.password);
      close();
    } catch (err) {
      setError(errorMessage(err, "Could not change the password"));
    } finally {
      setSaving(false);
    }
  }

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (next) onOpenChange(true);
        else close();
      }}
    >
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Change password</DialogTitle>
          <DialogDescription>
            {`Your other ${computers()} use the new password once they sync. The old password keeps working on the cloud copy until the next wipe.`}
          </DialogDescription>
        </DialogHeader>
        <div className="flex flex-col gap-2">
          <label htmlFor="change-old" className="text-xs">
            Current password
          </label>
          <PasswordInput
            id="change-old"
            autoComplete="current-password"
            value={old}
            disabled={saving}
            onChange={(event) => {
              setOld(event.target.value);
              setError(null);
            }}
          />
          <PasswordFields
            idPrefix="change"
            form={form}
            disabled={saving}
            onChange={(next) => {
              setForm(next);
              setError(null);
            }}
          />
          {error !== null ? (
            <p className="text-xs text-destructive">{error}</p>
          ) : (
            gate.hint !== null && (
              <p className="text-xs text-muted-foreground">{gate.hint}</p>
            )
          )}
        </div>
        <DialogFooter>
          <TipButton
            label="Cancel"
            variant="outline"
            disabled={saving}
            onClick={close}
          >
            Cancel
          </TipButton>
          <TipButton
            label="Change password"
            disabled={!ready}
            onClick={() => {
              void submit();
            }}
          >
            Change password
          </TipButton>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
