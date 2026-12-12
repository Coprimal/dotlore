import { useRef, useState } from "react";

import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { setRootName } from "@/lib/ipc";
import { useRoots } from "@/lib/roots";

const MAX_NAME = 64;

/** What `cloud::clean_name` drops: Cc controls and the bidi controls. */
const REFUSED = /[\p{Cc}\u061C\u200E\u200F\u202A-\u202E\u2066-\u2069]/u;

/** Whether the engine would store `name` as it is. */
export function nameAccepted(name: string): boolean {
  return (
    name.trim() !== "" &&
    name === name.trim() &&
    !REFUSED.test(name) &&
    [...name].length <= MAX_NAME
  );
}

/** The picked folder's name, when it differs from `previousName` and is a valid name. */
export function renameOffer(previousName: string, pickedPath: string): string | null {
  const base = pickedPath.split(/[/\\]/).filter((part) => part !== "").at(-1) ?? "";
  return base !== previousName && nameAccepted(base) ? base : null;
}

export type MoveRenameOffer = { slug: string; previousName: string; newName: string };

type MoveRenamePromptProps = {
  offer: MoveRenameOffer | null;
  onDone: () => void;
};

export function MoveRenamePrompt({ offer, onDone }: MoveRenamePromptProps) {
  const { refreshRoots, locked } = useRoots();
  const [busy, setBusy] = useState<"rename" | "keep" | null>(null);
  // A write that settles after Esc must not close a newer offer.
  const offerRef = useRef(offer);
  offerRef.current = offer;
  // The last offer keeps the text through the closing fade.
  const shownRef = useRef(offer);
  if (offer !== null) shownRef.current = offer;
  const shown = shownRef.current;

  /** Not awaited by the click: the busy state shows in the same frame. */
  async function choose(choice: "rename" | "keep") {
    if (offer === null || locked || busy !== null) return;
    const target = offer;
    const name = choice === "rename" ? target.newName : target.previousName;
    setBusy(choice);
    try {
      if (nameAccepted(name)) await setRootName(target.slug, name);
      await refreshRoots();
    } catch {
      // Banner is set by `run()`; the prompt stays open.
      return;
    } finally {
      setBusy(null);
    }
    if (offerRef.current === target) onDone();
  }

  return (
    <AlertDialog
      open={offer !== null}
      onOpenChange={(open) => {
        if (!open) onDone();
      }}
    >
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>{`Rename to "${shown?.newName ?? ""}"?`}</AlertDialogTitle>
          <AlertDialogDescription>
            {`The folder is now named ${shown?.newName ?? ""}. Use that name for this project on all your devices? Keep name shows ${shown?.previousName ?? ""} on all your devices.`}
          </AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogAction
            variant="outline"
            disabled={locked || busy !== null}
            onClick={(event) => {
              event.preventDefault();
              void choose("keep");
            }}
          >
            {busy === "keep" ? "Saving…" : "Keep name"}
          </AlertDialogAction>
          <AlertDialogAction
            disabled={locked || busy !== null}
            onClick={(event) => {
              event.preventDefault();
              void choose("rename");
            }}
          >
            {busy === "rename" ? "Renaming…" : "Rename"}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}
