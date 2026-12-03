import { ChevronDown } from "lucide-react";
import {
  useCallback,
  useEffect,
  useState,
  type ComponentProps,
  type ReactNode,
} from "react";

import {
  passwordGate,
  PasswordFields,
  PasswordInput,
  WipeCloudDataAlert,
  type PasswordForm,
} from "@/components/settings/WipeCloudDataAlert";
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
  dismissEncryptionNotice,
  encryptionStatus,
  listenSession,
  listenStatus,
  lock,
  reportError,
  setEncryptionChoice,
  setLockPolicy,
} from "@/lib/ipc";
import { computers, thisComputer } from "@/lib/os";
import { useRoots, useTaskLabel } from "@/lib/roots";
import {
  cloudChangedNotice,
  undecided,
  type EncryptionStatus,
  type LockPolicy,
  type SessionPayload,
} from "@/lib/types";

/**
 * `encryption_status`, read on mount and again on every `dotlore://status`
 * and `dotlore://session` push. `null` until the first read lands.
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
    const unStatus = listenStatus(() => refresh());
    const unSession = listenSession(() => refresh());
    return () => {
      void unStatus.then((fn) => fn());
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

  const reading = !status.settings_merged || status.joining;
  const selected = selectedOption(status);
  const choiceDisabled = reading || locked || running;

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
              disabled={locked}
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
    </div>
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
