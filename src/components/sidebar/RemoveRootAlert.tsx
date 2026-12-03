import { useRef, useState } from "react";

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
import { BLOCKED, forgetRoot } from "@/lib/ipc";
import { computers, thisComputer } from "@/lib/os";
import { useRoots } from "@/lib/roots";

type RemoveRootAlertProps = {
  slug: string | null;
  name: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** `unlink` asks before `onUnlink`; the default removes from Dotlore. */
  variant?: "remove" | "unlink";
  /** Runs the unlink; the dialog stays open, pending, until it settles. */
  onUnlink?: (slug: string) => Promise<void>;
};

export function RemoveRootAlert({
  slug,
  name,
  open,
  onOpenChange,
  variant = "remove",
  onUnlink,
}: RemoveRootAlertProps) {
  const { refreshRoots, locked } = useRoots();
  // The slug being unlinked. One alert serves every row, so a dialog reopened
  // on another row is not closed when an earlier unlink settles.
  const [unlinking, setUnlinking] = useState<string | null>(null);
  const slugRef = useRef(slug);
  slugRef.current = slug;

  /** Not awaited by the click: Cancel and Escape still close the dialog. */
  async function confirmUnlink() {
    if (slug === null || locked || unlinking !== null || !onUnlink) return;
    const target = slug;
    setUnlinking(target);
    try {
      await onUnlink(target);
    } finally {
      setUnlinking(null);
      if (slugRef.current === target) onOpenChange(false);
    }
  }

  if (variant === "unlink") {
    return (
      <AlertDialog open={open} onOpenChange={onOpenChange}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>Unlink {name}?</AlertDialogTitle>
            <AlertDialogDescription>
              {`Stop syncing this folder on ${thisComputer()}. Your files stay; link it again by choosing the folder.`}
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>Cancel</AlertDialogCancel>
            <AlertDialogAction
              disabled={locked || slug === null || unlinking !== null}
              onClick={(event) => {
                event.preventDefault();
                void confirmUnlink();
              }}
            >
              {unlinking !== null && unlinking === slug
                ? "Unlinking…"
                : "Unlink"}
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    );
  }

  /** Closes first: the remove runs as a footer task, the window stays usable. */
  async function confirm() {
    if (slug === null || locked) return;
    onOpenChange(false);
    try {
      if ((await forgetRoot(slug)) === BLOCKED) return;
      await refreshRoots();
    } catch {
      // Banner is set by `runTask()`.
    }
  }

  return (
    <AlertDialog open={open} onOpenChange={onOpenChange}>
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>Remove from Dotlore?</AlertDialogTitle>
          <AlertDialogDescription>
            {`Dotlore will stop syncing ${name} and hide it on ${thisComputer()}. Files stay on disk, and its copy in the cloud stays for your other ${computers()}. To keep it on Dotlore without syncing, unlink it instead.`}
          </AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel disabled={locked}>Cancel</AlertDialogCancel>
          <AlertDialogAction
            variant="destructive"
            disabled={locked || slug === null}
            onClick={(event) => {
              event.preventDefault();
              void confirm();
            }}
          >
            Remove from Dotlore
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}
