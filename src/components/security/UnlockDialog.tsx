import { Lock } from "lucide-react";
import { useEffect, useState, type ComponentProps, type ReactNode } from "react";

import { WipeCloudDataAlert } from "@/components/settings/WipeCloudDataAlert";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { errorMessage } from "@/lib/errors";
import { unlock } from "@/lib/ipc";
import { useRoots } from "@/lib/roots";
import {
  listenOpenUnlock,
  onUnlockRequest,
  requestUnlockDialog as requestUnlock,
  takeOpenUnlock,
} from "@/lib/types";

/** Open the hosted unlock dialog. Every Unlock button calls this. */
export { requestUnlock };

export type UnlockResult = { open: false } | { open: true; error: string };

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

/** Hosted once in `App`; opened by `requestUnlock()` or the tray's "Unlock…". */
export function UnlockDialog({
  initialForgotOpen = false,
}: {
  /** Render the "Forgot password?" section expanded. */
  initialForgotOpen?: boolean;
}) {
  const { refreshRoots } = useRoots();
  const [open, setOpen] = useState(false);
  const [wasOpen, setWasOpen] = useState(open);
  const [password, setPassword] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [forgotOpen, setForgotOpen] = useState(initialForgotOpen);
  const [wipeOpen, setWipeOpen] = useState(false);

  // The dialog stays mounted: start fresh every time it opens, and drop a
  // typed password however it closes (Cancel, Escape, success).
  if (open !== wasOpen) {
    setWasOpen(open);
    setPassword("");
    if (open) {
      setError(null);
      setForgotOpen(initialForgotOpen);
    }
  }

  useEffect(() => {
    const show = () => setOpen(true);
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
  }, []);

  async function submit() {
    if (busy || password.length === 0) return;
    setBusy(true);
    setError(null);
    const result = await submitUnlock(unlock, password);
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
              <DialogTitle>Unlock Dotlore</DialogTitle>
              <DialogDescription>
                Enter the encryption password to read and sync sensitive
                files.
              </DialogDescription>
            </DialogHeader>
            <div className="flex flex-col gap-2">
              <label htmlFor="unlock-password" className="text-xs">
                Password
              </label>
              <Input
                id="unlock-password"
                type="password"
                autoComplete="current-password"
                autoFocus
                value={password}
                disabled={busy}
                onChange={(event) => setPassword(event.target.value)}
              />
              {error !== null && (
                <p className="text-xs text-destructive">{error}</p>
              )}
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
              {forgotOpen && (
                <div className="flex flex-col items-start gap-2 rounded-2xl bg-muted/40 p-3 text-xs ring-1 ring-foreground/5">
                  <p>
                    The password cannot be recovered, and Dotlore cannot
                    decrypt the cloud copy without it. The only fix is to wipe
                    the cloud copy and sync again with a new password. Files on
                    your Macs are not touched by a wipe: your other Macs sync
                    again, and any copy that differs shows up as a conflict
                    file.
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
      <WipeCloudDataAlert
        open={wipeOpen}
        onOpenChange={setWipeOpen}
        initialEncrypt
        compareAndSet={false}
      />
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
