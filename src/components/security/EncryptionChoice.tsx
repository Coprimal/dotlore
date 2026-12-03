import { Loader2 } from "lucide-react";
import { useId, useState } from "react";

import {
  PasswordFields,
  passwordGate,
  type PasswordForm,
} from "@/components/settings/WipeCloudDataAlert";
import { Button } from "@/components/ui/button";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { errorMessage } from "@/lib/errors";
import {
  BLOCKED,
  reportError,
  setEncryptionChoice,
  wipeCloudData,
} from "@/lib/ipc";
import { anotherComputer, computers, thisComputer } from "@/lib/os";
import { useRoots } from "@/lib/roots";
import {
  isAlreadyDecided,
  type EncryptionStatus,
  type WipeSeen,
} from "@/lib/types";

/** The selected radio card plus the password fields. */
export type ChoiceForm = PasswordForm & { option: "encrypt" | "plain" };

/** Keep unencrypted needs no password; Encrypt needs [`passwordGate`]. */
export function confirmEnabled(form: ChoiceForm): boolean {
  return form.option === "plain" || passwordGate(form).ok;
}

export type ConfirmDeps = {
  wipeCloudData: typeof wipeCloudData;
  setEncryptionChoice: typeof setEncryptionChoice;
  /** The cloud state the dialog was opened with. */
  seen: WipeSeen;
  /** Problems a finished wipe still carries (failed rebuilds, unpublished key). */
  warn?: (message: string) => void;
};

export type ConfirmResult = { open: false } | { open: true; message: string };

export const BLOCKED_MESSAGE =
  "Wait for the current task to finish, then confirm again";

/** The engine refused a stale confirm: the dialog now shows the new state. */
export const CHANGED_MESSAGE =
  "The cloud folder changed — review and confirm again";

/** The cloud state a dialog opened with `status` shows. */
export function seenOf(status: EncryptionStatus): WipeSeen {
  return { epoch_id: status.epoch_id, choice: status.choice };
}

/**
 * The host pinned another cloud state (after a refused Confirm): the form
 * is reset, so the next Confirm is a fresh decision against what is shown.
 */
export function seenChanged(prev: WipeSeen, next: WipeSeen): boolean {
  return prev.epoch_id !== next.epoch_id || prev.choice !== next.choice;
}

/**
 * Record the answer. Keep unencrypted records `plain`; Encrypt wipes into a
 * new encrypted epoch, and the engine records `encrypted` itself once it has
 * joined it, so a failed wipe never records a decision. Both carry `seen`,
 * so a cloud that moved refuses them ([`CHANGED_MESSAGE`]). `BLOCKED`
 * (another task holds the slot) is not a confirmation: nothing is recorded.
 */
export async function runConfirm(
  deps: ConfirmDeps,
  form: ChoiceForm,
): Promise<ConfirmResult> {
  try {
    if (form.option === "plain") {
      await deps.setEncryptionChoice("plain", deps.seen);
      return { open: false };
    }
    const report = await deps.wipeCloudData({
      encrypt: true,
      password: form.password,
      seen: deps.seen,
    });
    if (report === BLOCKED) return { open: true, message: BLOCKED_MESSAGE };
    if (report.failed.length > 0) {
      const slugs = report.failed.map((f) => f.slug).join(", ");
      deps.warn?.(
        `Could not rebuild: ${slugs}. Add them again from the sidebar.`,
      );
    }
    if (report.key_wrap_published === false) {
      deps.warn?.(
        `Encryption is on, but the key is not in the cloud folder yet, so your other ${computers()} cannot unlock. Dotlore will retry.`,
      );
    }
    return { open: false };
  } catch (err) {
    const message = errorMessage(err, "Could not save your choice");
    return {
      open: true,
      message: isAlreadyDecided(message) ? CHANGED_MESSAGE : message,
    };
  }
}

const EMPTY_FORM: ChoiceForm = {
  option: "encrypt",
  password: "",
  confirm: "",
  understood: false,
};

/**
 * The encryption choice shared by the upgrade prompt (Phase 6) and
 * onboarding (Phase 7). Encrypt is preselected. No cancel: the host decides
 * when it may close (`onDone`).
 */
export function EncryptionChoice({
  status,
  cloudHasData,
  onDone,
  onConfirmingChange,
}: {
  /** The status the dialog was opened with: gives `seen` and `outdated_devices`. */
  status: EncryptionStatus;
  /** The cloud already holds data, so Encrypt wipes and rebuilds it. */
  cloudHasData: boolean;
  /** Called once the choice is recorded. */
  onDone: () => void;
  /** True while Confirm runs, so the host keeps it open during its own wipe. */
  onConfirmingChange?: (confirming: boolean) => void;
}) {
  const { refreshRoots } = useRoots();
  const id = useId();
  const [form, setForm] = useState<ChoiceForm>(EMPTY_FORM);
  const [confirming, setConfirming] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const [pinned, setPinned] = useState<WipeSeen>(() => seenOf(status));

  // Re-pinned to another cloud state: drop what was typed for the old one.
  const seen = seenOf(status);
  if (seenChanged(pinned, seen)) {
    setPinned(seen);
    setForm(EMPTY_FORM);
    setMessage(CHANGED_MESSAGE);
  }

  const encrypt = form.option === "encrypt";
  const outdated = status.outdated_devices;
  const gate = passwordGate(form);
  const label =
    encrypt && cloudHasData && outdated.length > 0 ? "Enable anyway" : "Confirm";

  function choose(option: ChoiceForm["option"]) {
    setForm({ ...form, option });
    setMessage(null);
  }

  async function confirm() {
    if (confirming || !confirmEnabled(form)) return;
    // Latch the host first: the wipe takes the task slot at once.
    setConfirming(true);
    onConfirmingChange?.(true);
    setMessage(null);
    const result = await runConfirm(
      {
        wipeCloudData,
        setEncryptionChoice,
        seen,
        warn: reportError,
      },
      form,
    );
    setConfirming(false);
    onConfirmingChange?.(false);
    if (result.open) {
      setMessage(result.message);
      return;
    }
    setForm(EMPTY_FORM);
    void refreshRoots();
    onDone();
  }

  return (
    <div className="flex flex-col gap-3 text-sm">
      <ul className="flex list-disc flex-col gap-1 pl-4 text-xs text-muted-foreground">
        <li>Encryption is turned on with one password.</li>
        <li>{`Sensitive files are encrypted before they leave ${thisComputer()}.`}</li>
        <li>{`Files on your ${computers()} stay readable for your AI tools.`}</li>
        <li>{`To receive a sensitive change from ${anotherComputer()}, unlock Dotlore.`}</li>
        <li>While locked, only those files wait; everything else syncs.</li>
      </ul>
      <div
        role="radiogroup"
        aria-label="Cloud encryption"
        className="flex flex-col gap-2"
      >
        <label className="flex items-start gap-2 rounded-2xl p-3 ring-1 ring-foreground/10 has-checked:ring-primary">
          <input
            type="radio"
            name={`${id}-option`}
            checked={encrypt}
            disabled={confirming}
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
        <label className="flex items-start gap-2 rounded-2xl p-3 ring-1 ring-foreground/10 has-checked:ring-primary">
          <input
            type="radio"
            name={`${id}-option`}
            checked={!encrypt}
            disabled={confirming}
            onChange={() => choose("plain")}
            className="mt-1 size-3.5 accent-primary"
          />
          <span className="flex flex-col">
            Keep unencrypted (cloud copy stays readable, like today)
          </span>
        </label>
      </div>
      {encrypt && (
        <>
          {cloudHasData && (
            <>
              <ul className="flex list-disc flex-col gap-1 pl-4 text-xs text-muted-foreground">
                <li>The cloud copy of every project is rebuilt encrypted.</li>
                <li>{`Files on ${thisComputer()} are not touched.`}</li>
                <li>{`Other ${computers()} sync again after they update Dotlore.`}</li>
              </ul>
              {outdated.length > 0 && (
                <div className="rounded-2xl bg-muted/40 p-3 text-xs ring-1 ring-foreground/5">
                  <p className="text-size-warning">
                    {`These ${computers()} have not updated Dotlore yet and cannot read encrypted files. Until they update, they may keep uploading readable copies:`}
                  </p>
                  <ul className="mt-1 list-disc pl-4">
                    {outdated.map((name) => (
                      <li key={name}>{name}</li>
                    ))}
                  </ul>
                </div>
              )}
            </>
          )}
          <PasswordFields
            idPrefix={id}
            form={form}
            disabled={confirming}
            onChange={(next) => setForm({ ...next, option: form.option })}
            label="Password"
          />
          {gate.hint !== null && (
            <p className="text-xs text-muted-foreground">{gate.hint}</p>
          )}
        </>
      )}
      {message !== null && (
        <p role="alert" className="text-xs text-destructive">
          {message}
        </p>
      )}
      <div className="flex justify-end">
        <Tooltip>
          <TooltipTrigger
            render={
              <Button
                aria-label={label}
                disabled={confirming || !confirmEnabled(form)}
                onClick={() => void confirm()}
              />
            }
          >
            {confirming && (
              <Loader2 aria-hidden className="size-3.5 animate-spin" />
            )}
            {label}
          </TooltipTrigger>
          <TooltipContent>{label}</TooltipContent>
        </Tooltip>
      </div>
    </div>
  );
}
