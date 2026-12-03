import { Eye, EyeOff } from "lucide-react";
import { useEffect, useState, type ComponentProps } from "react";

import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import {
  BLOCKED,
  encryptionStatus,
  listenCycle,
  reportError,
  wipeCloudData,
  type WipeOptions,
} from "@/lib/ipc";
import { useRoots, useTaskLabel } from "@/lib/roots";
import {
  cloudChangedNotice,
  undecided,
  type EncryptionStatus,
} from "@/lib/types";

/** The engine's `MIN_PASSWORD_CHARS`. */
export const MIN_PASSWORD_CHARS = 10;

export const FORGOT_PASSWORD_COPY =
  "If you forget this password, the only fix is to wipe the cloud copy and sync again from your Macs. Files on your Macs are not touched by a wipe.";

export const UNDERSTAND_LABEL =
  "I understand that a forgotten password means wiping and syncing again";

export type PasswordForm = {
  password: string;
  confirm: string;
  understood: boolean;
};

/**
 * Whether a new password may be set: long enough (code points, like the
 * engine's `chars().count()`), typed twice the same, and "I understand…"
 * ticked. `hint` says what is still missing.
 */
export function passwordGate(form: PasswordForm): {
  ok: boolean;
  hint: string | null;
} {
  if (Array.from(form.password).length < MIN_PASSWORD_CHARS) {
    return {
      ok: false,
      hint: `Use at least ${MIN_PASSWORD_CHARS} characters.`,
    };
  }
  if (form.password !== form.confirm) {
    return { ok: false, hint: "The passwords do not match." };
  }
  if (!form.understood) {
    return { ok: false, hint: 'Tick "I understand…" to continue.' };
  }
  return { ok: true, hint: null };
}

/**
 * The Wipe dialog's "Encrypt sensitive files" default: on for an encrypted
 * or undecided cloud, off only when the cloud chose `plain`, so a cleanup
 * wipe never silently turns encryption off.
 */
export function defaultEncrypt(status: EncryptionStatus): boolean {
  return status.enabled || undecided(status);
}

/** [`seenFor`]'s verdict once the cloud moved on while the dialog was open. */
export const CLOUD_CHANGED = "changed";

/**
 * The status a compare-and-set Wipe acts on: `pinned`, the first merged
 * status read since the dialog opened, so `seen` is what the user saw when
 * it opened, not what the last push said. [`CLOUD_CHANGED`] once a later
 * read shows another epoch, choice or encryption state; `null` while no
 * merged status is pinned yet or the latest read is not merged.
 */
export function seenFor(
  pinned: EncryptionStatus | null,
  latest: EncryptionStatus | null,
): EncryptionStatus | typeof CLOUD_CHANGED | null {
  if (pinned === null) return null;
  if (latest === null) return pinned;
  if (
    latest.epoch_id !== pinned.epoch_id ||
    latest.choice !== pinned.choice ||
    latest.enabled !== pinned.enabled
  ) {
    return CLOUD_CHANGED;
  }
  return latest.settings_merged ? pinned : null;
}

/**
 * What Wipe sends, or `null` while it may not run. Encrypting needs a form
 * that passes [`passwordGate`]. A plain wipe, and an encrypting one with
 * `compareAndSet`, carry the cloud state this dialog showed (`seen`, from
 * [`seenFor`]): if another Mac turned encryption on or set a new key since,
 * the engine refuses instead of silently overriding it for every Mac. They
 * wait for a merged status, as the engine refuses `seen` before that. The
 * forgot-password wipe encrypts without `seen`, so a locked Mac can still
 * reset. `escape`: another Mac's change waits for this Mac (R1), so the
 * paused cloud never reads as merged; the wipe is then the way out, plain or
 * encrypting, and carries no `seen`.
 */
export function wipeRequest(
  encrypt: boolean,
  form: PasswordForm,
  status: EncryptionStatus | null,
  compareAndSet: boolean,
  escape = false,
): WipeOptions | null {
  if (encrypt && !passwordGate(form).ok) return null;
  if (encrypt && (escape || !compareAndSet)) {
    return { encrypt: true, password: form.password };
  }
  if (escape) return { encrypt: false };
  if (status === null || !status.settings_merged) return null;
  const seen = { epoch_id: status.epoch_id, choice: status.choice };
  return encrypt
    ? { encrypt: true, password: form.password, seen }
    : { encrypt: false, seen };
}

type WipeCloudDataAlertProps = {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** The checkbox each time the dialog opens. */
  initialEncrypt: boolean;
  /**
   * Encrypting carries `seen` too (a choice or cleanup wipe), so a key
   * another Mac just set is not silently replaced. `false` only for the
   * forgot-password wipe, which must work on a locked Mac.
   */
  compareAndSet: boolean;
  /**
   * Test-only: the status and form it mounts with (SSR tests run no effects
   * or input). Never pass these from production code: `initialStatus` seeds
   * `pinned`, the cloud state a compare-and-set Wipe acts on.
   */
  initialStatus?: EncryptionStatus | null;
  /** Test-only, like `initialStatus`. */
  initialForm?: PasswordForm;
};

const EMPTY_FORM: PasswordForm = { password: "", confirm: "", understood: false };

export function WipeCloudDataAlert({
  open,
  onOpenChange,
  initialEncrypt,
  compareAndSet,
  initialStatus = null,
  initialForm = EMPTY_FORM,
}: WipeCloudDataAlertProps) {
  const { refreshRoots, setBanner } = useRoots();
  const running = useTaskLabel() !== null;
  const [encrypt, setEncrypt] = useState(initialEncrypt);
  const [form, setForm] = useState<PasswordForm>(initialForm);
  const [wasOpen, setWasOpen] = useState(open);
  const [status, setStatus] = useState<EncryptionStatus | null>(initialStatus);
  const [pinned, setPinned] = useState<EncryptionStatus | null>(
    initialStatus?.settings_merged ? initialStatus : null,
  );
  const [statusFailed, setStatusFailed] = useState(false);

  // The dialog stays mounted: start fresh every time it opens (no status
  // from an earlier open), and drop typed passwords however it closes.
  if (open !== wasOpen) {
    setWasOpen(open);
    setForm(EMPTY_FORM);
    if (open) {
      setEncrypt(initialEncrypt);
      setStatus(null);
      setPinned(null);
      setStatusFailed(false);
    }
  }

  // Read on open and again at the end of every daemon cycle while open (an
  // unchanged `dotlore://status` is not sent again): the first merged read
  // is pinned as what the user saw, later reads only show whether the cloud
  // moved on since (README design rule 11).
  useEffect(() => {
    if (!open) return;
    let live = true;
    const read = () => {
      void encryptionStatus()
        .then((next) => {
          if (!live) return;
          setStatus(next);
          if (next.settings_merged) {
            setPinned((current) => current ?? next);
          }
          setStatusFailed(false);
        })
        .catch(() => {
          if (live) setStatusFailed(true);
        });
    };
    read();
    const unlisten = listenCycle((running) => {
      if (!running) read();
    });
    return () => {
      live = false;
      void unlisten.then((stop) => stop());
    };
  }, [open]);

  const gate = passwordGate(form);
  const seen = seenFor(pinned, status);
  const changed = seen === CLOUD_CHANGED;
  // This dialog's own latest read, not the host's: a change still waits.
  const escape = (status?.pendingChange ?? null) !== null;
  const request = wipeRequest(
    encrypt,
    form,
    changed ? null : seen,
    compareAndSet,
    escape,
  );
  const outdated = status?.outdated_devices ?? [];
  const turnsOff = !encrypt && status?.enabled === true;
  const statusHint =
    changed && !escape && (!encrypt || compareAndSet)
      ? "The cloud changed while this dialog was open — close and reopen it."
      : request !== null || (encrypt && !gate.ok)
        ? null
        : statusFailed
          ? "Could not read the cloud folder's encryption state. Close and try again."
          : "Reading the cloud folder…";

  /** Closes first: the wipe runs as a footer task, the window stays usable. */
  async function confirm() {
    if (running || request === null) return;
    onOpenChange(false);
    setForm(EMPTY_FORM);
    try {
      const report = await wipeCloudData(request);
      if (report === BLOCKED) return;
      await refreshRoots();
      if (report.failed.length > 0) {
        const slugs = report.failed.map((f) => f.slug).join(", ");
        reportError(
          `Could not rebuild: ${slugs}. Add them again from the sidebar.`,
        );
      }
      if (request.encrypt && report.key_wrap_published === false) {
        reportError(
          "Encryption is on, but the key is not in the cloud folder yet, so your other Macs cannot unlock. Dotlore will retry.",
        );
      }
    } catch (err) {
      // Banner is set by `runTask()`, except for a cloud that moved.
      const notice = cloudChangedNotice(err);
      if (notice !== null) setBanner(notice);
    }
  }

  return (
    <AlertDialog open={open} onOpenChange={onOpenChange}>
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>Wipe all synced data?</AlertDialogTitle>
          <AlertDialogDescription>
            This deletes everything Dotlore has synced to your cloud folder,
            for every Mac, and rebuilds each project from what it tracks
            now. Files in your projects are not touched. Your other Macs
            sync again by themselves once they run an up-to-date Dotlore.
          </AlertDialogDescription>
        </AlertDialogHeader>
        <div className="flex flex-col gap-3 text-sm">
          <label className="flex items-center gap-2">
            <input
              type="checkbox"
              checked={encrypt}
              disabled={running}
              onChange={(event) => setEncrypt(event.target.checked)}
              className="size-3.5 accent-primary"
            />
            Encrypt sensitive files
          </label>
          {turnsOff && (
            <p className="text-xs text-size-warning">
              Encryption will be turned off: sensitive files are republished
              readable to anyone who can open your cloud folder.
            </p>
          )}
          {statusHint !== null && (
            <p className="text-xs text-muted-foreground">{statusHint}</p>
          )}
          {encrypt && (
            <>
              {(!compareAndSet || escape) && (
                <p className="text-xs text-size-warning">
                  This replaces the encryption key for every Mac, including a
                  key another Mac set moments ago.
                </p>
              )}
              <ul className="flex list-disc flex-col gap-1 pl-4 text-xs text-muted-foreground">
                <li>
                  Every project's cloud copy and history is deleted and
                  republished. Files on this Mac are not touched.
                </li>
                <li>
                  Other Macs sync again by themselves after they update
                  Dotlore.
                </li>
                <li>
                  Old password keys, and anything an outdated Mac uploads, stay
                  in the cloud until the next wipe. A Mac that stays offline
                  through the whole change may upload its old history once;
                  the next wipe removes that too.
                </li>
                <li>
                  File names, sizes and change times stay visible to your
                  cloud provider. Only the content is encrypted.
                </li>
                <li>
                  Trash copies of sensitive files deleted while locked stay
                  encrypted.
                </li>
                <li>
                  Anyone who can write to your cloud folder could try to
                  change the key or turn encryption off. Your other Macs do
                  not follow on their own: each pauses sync until you approve
                  the change there.
                </li>
              </ul>
              {outdated.length > 0 && (
                <div className="rounded-2xl bg-muted/40 p-3 text-xs ring-1 ring-foreground/5">
                  <p className="text-size-warning">
                    These Macs have not updated Dotlore yet and cannot read
                    encrypted files. Until they update, they may keep uploading
                    readable copies:
                  </p>
                  <ul className="mt-1 list-disc pl-4">
                    {outdated.map((name) => (
                      <li key={name}>{name}</li>
                    ))}
                  </ul>
                </div>
              )}
              <PasswordFields
                idPrefix="wipe"
                form={form}
                disabled={running}
                onChange={setForm}
              />
              {gate.hint !== null && (
                <p className="text-xs text-muted-foreground">{gate.hint}</p>
              )}
            </>
          )}
        </div>
        <AlertDialogFooter>
          <AlertDialogCancel disabled={running}>Cancel</AlertDialogCancel>
          <AlertDialogAction
            variant="destructive"
            disabled={running || request === null}
            onClick={(event) => {
              event.preventDefault();
              void confirm();
            }}
          >
            {encrypt && outdated.length > 0 ? "Enable anyway" : "Wipe"}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}

/** A password input with an eye button that shows the typed text. */
export function PasswordInput({
  disabled,
  ...props
}: Omit<ComponentProps<typeof Input>, "type">) {
  const [shown, setShown] = useState(false);
  const label = shown ? "Hide password" : "Show password";
  return (
    <div className="relative">
      <Input
        type={shown ? "text" : "password"}
        disabled={disabled}
        className="pr-9"
        {...props}
      />
      <Tooltip>
        <TooltipTrigger
          render={
            <Button
              type="button"
              variant="ghost"
              size="icon-sm"
              aria-label={label}
              aria-pressed={shown}
              disabled={disabled}
              className="absolute top-0.5 right-0.5 text-muted-foreground"
              onClick={() => setShown((current) => !current)}
            />
          }
        >
          {shown ? <EyeOff /> : <Eye />}
        </TooltipTrigger>
        <TooltipContent>{label}</TooltipContent>
      </Tooltip>
    </div>
  );
}

/**
 * New password, confirm, the forgotten-password fact and the required
 * "I understand…" box (README design rule 12). Shared with Change password.
 */
export function PasswordFields({
  idPrefix,
  form,
  disabled,
  onChange,
  label = "New password",
}: {
  idPrefix: string;
  form: PasswordForm;
  disabled: boolean;
  onChange: (form: PasswordForm) => void;
  label?: string;
}) {
  const hint = `At least ${MIN_PASSWORD_CHARS} characters`;
  return (
    <div className="flex flex-col gap-2">
      <label htmlFor={`${idPrefix}-password`} className="text-xs">
        {label}
      </label>
      <PasswordInput
        id={`${idPrefix}-password`}
        autoComplete="new-password"
        minLength={MIN_PASSWORD_CHARS}
        placeholder={hint}
        value={form.password}
        disabled={disabled}
        onChange={(event) =>
          onChange({ ...form, password: event.target.value })
        }
      />
      <label htmlFor={`${idPrefix}-confirm`} className="text-xs">
        Confirm password
      </label>
      <PasswordInput
        id={`${idPrefix}-confirm`}
        autoComplete="new-password"
        minLength={MIN_PASSWORD_CHARS}
        placeholder="Type it again"
        value={form.confirm}
        disabled={disabled}
        onChange={(event) =>
          onChange({ ...form, confirm: event.target.value })
        }
      />
      <p className="text-xs text-size-warning">{FORGOT_PASSWORD_COPY}</p>
      <label className="flex items-start gap-2 text-xs">
        <input
          type="checkbox"
          checked={form.understood}
          disabled={disabled}
          onChange={(event) =>
            onChange({ ...form, understood: event.target.checked })
          }
          className="mt-0.5 size-3.5 shrink-0 accent-primary"
        />
        {UNDERSTAND_LABEL}
      </label>
    </div>
  );
}
