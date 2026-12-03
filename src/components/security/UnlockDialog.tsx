import { Lock } from "lucide-react";
import {
  useEffect,
  useRef,
  useState,
  type ComponentProps,
  type ReactNode,
} from "react";

import {
  PasswordInput,
  WipeCloudDataAlert,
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
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { errorMessage } from "@/lib/errors";
import { approveRekey, encryptionStatus, unlock } from "@/lib/ipc";
import { computer, computers, thisComputer } from "@/lib/os";
import { useRoots } from "@/lib/roots";
import {
  listenOpenUnlock,
  onUnlockRequest,
  requestUnlockDialog as requestUnlock,
  takeOpenUnlock,
  type EncryptionStatus,
} from "@/lib/types";

/** Open the hosted unlock dialog. Every Unlock button calls this. */
export { requestUnlock };

export type UnlockResult = { open: false } | { open: true; error: string };

type PendingChange = EncryptionStatus["pendingChange"];

/** `approve`: approve another Mac's new encryption password (R1). */
export type UnlockMode = "unlock" | "approve";

/**
 * Where the typed password goes in `mode`. A pending re-key tries the
 * approval first (the old epoch's wrap would refuse the new password), then
 * falls back to a plain unlock, so the old password still unlocks. When both
 * fail, the approval's error shows unless it was only a wrong password (e.g.
 * "the new epoch is still downloading"). With the old password, Argon2 runs
 * twice, once per wrap; sync is paused while the change waits anyway.
 * `pendingChange` may be the dialog's still-running read: a submit awaits it
 * first (autofill + Enter can come before it resolves).
 */
export function unlockAction(
  mode: UnlockMode,
  pendingChange?: PendingChange | Promise<PendingChange>,
): (password: string) => Promise<void> {
  if (mode === "approve") return approveRekey;
  return async (password) => {
    if ((await pendingChange) !== "rekey") return unlock(password);
    try {
      await approveRekey(password);
    } catch (approveErr) {
      try {
        await unlock(password);
      } catch (unlockErr) {
        throw errorMessage(approveErr, "") === "wrong password"
          ? unlockErr
          : approveErr;
      }
    }
  };
}

/** Try the password: close on success, stay open with the reason otherwise. */
export async function submitUnlock(
  unlockWith: (password: string) => Promise<void>,
  password: string,
): Promise<UnlockResult> {
  try {
    await unlockWith(password);
    return { open: false };
  } catch (err) {
    return { open: true, error: errorMessage(err, "Could not unlock") };
  }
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

/**
 * Unlock mode: hosted once in `App`; opened by `requestUnlock()` or the
 * tray's "Unlock…". Approve mode: its host opens it through `open`.
 */
export function UnlockDialog({
  initialForgotOpen = false,
  mode = "unlock",
  open: hostOpen = false,
  onOpenChange,
}: {
  /** Render the "Forgot password?" section expanded. */
  initialForgotOpen?: boolean;
  mode?: UnlockMode;
  /** Approve mode only: the host's open state. */
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
}) {
  const approve = mode === "approve";
  const { refreshRoots } = useRoots();
  const [ownOpen, setOwnOpen] = useState(false);
  const open = approve ? hostOpen : ownOpen;
  const setOpen = (next: boolean) => {
    if (approve) onOpenChange?.(next);
    else setOwnOpen(next);
  };
  const [wasOpen, setWasOpen] = useState(open);
  const [password, setPassword] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [forgotOpen, setForgotOpen] = useState(initialForgotOpen);
  const [wipeOpen, setWipeOpen] = useState(false);
  const [pendingChange, setPendingChange] = useState<PendingChange>(null);
  // This open's `encryptionStatus()` read; a submit awaits the same promise.
  const pendingRead = useRef<Promise<PendingChange> | null>(null);

  // The dialog stays mounted: start fresh every time it opens, and drop a
  // typed password however it closes (Cancel, Escape, success).
  if (open !== wasOpen) {
    setWasOpen(open);
    setPassword("");
    if (open) {
      setError(null);
      setForgotOpen(initialForgotOpen);
      setPendingChange(null);
    }
  }

  // Unlock mode: read the pending change once per open, off the click.
  useEffect(() => {
    if (approve || !open) return;
    let live = true;
    const read = encryptionStatus()
      .then((status) => status.pendingChange ?? null)
      .catch(() => null);
    pendingRead.current = read;
    void read.then((change) => {
      if (live) setPendingChange(change);
    });
    return () => {
      live = false;
      pendingRead.current = null;
    };
  }, [approve, open]);

  useEffect(() => {
    // Only the hosted unlock dialog answers unlock requests.
    if (approve) return;
    const show = () => setOwnOpen(true);
    const unsubscribe = onUnlockRequest(show);
    // Take-once: a tray "Unlock…" that built this window.
    void takeOpenUnlock()
      .then((pending) => {
        if (pending) show();
      })
      .catch(() => {});
    const unlisten = listenOpenUnlock(show);
    return () => {
      unsubscribe();
      void unlisten.then((stop) => stop());
    };
  }, [approve]);

  async function submit() {
    if (busy || password.length === 0) return;
    setBusy(true);
    setError(null);
    const result = await submitUnlock(
      unlockAction(mode, pendingRead.current ?? pendingChange),
      password,
    );
    setBusy(false);
    if (result.open) {
      setError(result.error);
      return;
    }
    setOpen(false);
    void refreshRoots();
  }

  return (
    <>
      <Dialog open={open} onOpenChange={setOpen}>
        <DialogContent>
          <form
            className="flex flex-col gap-6"
            onSubmit={(event) => {
              event.preventDefault();
              void submit();
            }}
          >
            <DialogHeader>
              <DialogTitle>
                {approve ? "Enter the new password" : "Unlock Dotlore"}
              </DialogTitle>
              <DialogDescription>
                {approve
                  ? `Another ${computer()} changed the encryption password. Enter the new password to keep syncing on ${thisComputer()}.`
                  : pendingChange === "rekey"
                    ? `Another ${computer()} changed the encryption password. Enter the new password set there to keep syncing; the old password still unlocks ${thisComputer()}.`
                    : "Enter the encryption password to read and sync sensitive files."}
              </DialogDescription>
            </DialogHeader>
            <div className="flex flex-col gap-2">
              <label htmlFor={`${mode}-password`} className="text-xs">
                {approve ? "New password" : "Password"}
              </label>
              <PasswordInput
                id={`${mode}-password`}
                autoComplete="current-password"
                autoFocus
                value={password}
                disabled={busy}
                onChange={(event) => setPassword(event.target.value)}
              />
              {error !== null && (
                <p className="text-xs text-destructive">{error}</p>
              )}
              {/* Approve mode: Settings › Wipe cloud data is the way out. */}
              {!approve && (
                <div>
                  <TipButton
                    label="Forgot password?"
                    type="button"
                    variant="link"
                    size="sm"
                    className="h-auto px-0 text-xs"
                    aria-expanded={forgotOpen}
                    onClick={() => setForgotOpen((current) => !current)}
                  >
                    Forgot password?
                  </TipButton>
                </div>
              )}
              {!approve && forgotOpen && (
                <div className="flex flex-col items-start gap-2 rounded-2xl bg-muted/40 p-3 text-xs ring-1 ring-foreground/5">
                  <p>
                    {`The password cannot be recovered, and Dotlore cannot decrypt the cloud copy without it. The only fix is to wipe the cloud copy and sync again with a new password. Files on your ${computers()} are not touched by a wipe: your other ${computers()} sync again, and any copy that differs shows up as a conflict file.`}
                  </p>
                  <TipButton
                    label="Wipe and set a new password…"
                    type="button"
                    variant="destructive"
                    size="sm"
                    disabled={busy}
                    onClick={() => {
                      setOpen(false);
                      setWipeOpen(true);
                    }}
                  >
                    Wipe and set a new password…
                  </TipButton>
                </div>
              )}
            </div>
            <DialogFooter>
              <TipButton
                label="Cancel"
                type="button"
                variant="outline"
                disabled={busy}
                onClick={() => setOpen(false)}
              >
                Cancel
              </TipButton>
              <TipButton
                label="Unlock"
                type="submit"
                disabled={busy || password.length === 0}
              >
                Unlock
              </TipButton>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
      {!approve && (
        <WipeCloudDataAlert
          open={wipeOpen}
          onOpenChange={setWipeOpen}
          initialEncrypt
          compareAndSet={false}
        />
      )}
    </>
  );
}

/** Stands in for locked content, in the same slot; its button opens the dialog. */
export function LockedPlaceholder() {
  return (
    <div className="flex min-h-0 flex-1 flex-col items-center justify-center gap-3 px-6">
      <Lock className="size-5 text-muted-foreground" aria-hidden />
      <p className="text-center text-muted-foreground">
        This file is encrypted. Unlock Dotlore to see it.
      </p>
      <TipButton label="Unlock" type="button" size="sm" onClick={requestUnlock}>
        Unlock
      </TipButton>
    </div>
  );
}
