import { useEffect, useRef, useState } from "react";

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
import { setRootName } from "@/lib/ipc";
import { useRoots } from "@/lib/roots";

const MAX_NAME = 64;

/** The name to store: trimmed, an empty one clears the override (`null`). */
export function renameValue(raw: string): string | null {
  const trimmed = raw.trim();
  return trimmed === "" ? null : trimmed;
}

/** Over 64 code points once trimmed (an emoji counts as one). */
export function renameInvalid(raw: string): boolean {
  return [...raw.trim()].length > MAX_NAME;
}

type RenameRootDialogProps = {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  slug: string;
  /** The name shown now. */
  current: string;
  writeDisabled: boolean;
};

export function RenameRootDialog({
  open,
  onOpenChange,
  slug,
  current,
  writeDisabled,
}: RenameRootDialogProps) {
  const { refreshRoots } = useRoots();
  const [name, setName] = useState(current);
  const [saving, setSaving] = useState(false);
  // Bumped on every open: a save that settles after the dialog was closed (or
  // reopened on another row) must not close it.
  const session = useRef(0);
  const wasOpen = useRef(false);

  // Reset only when the dialog opens: the refresh after a save, or a rename
  // synced from another device, changes `current` while it is open.
  useEffect(() => {
    if (open && !wasOpen.current) {
      session.current += 1;
      setName(current);
      setSaving(false);
    }
    wasOpen.current = open;
  }, [open, current]);

  const invalid = renameInvalid(name);
  const unchanged = name.trim() === current;

  /** Not awaited by the click: the saving state shows in the same frame. */
  async function save() {
    if (saving || writeDisabled || invalid || unchanged) return;
    const opened = session.current;
    setSaving(true);
    try {
      await setRootName(slug, renameValue(name));
      await refreshRoots();
    } catch {
      // Banner is set by `run()`; the dialog stays open.
      if (session.current === opened) setSaving(false);
      return;
    }
    if (session.current !== opened) return;
    setSaving(false);
    onOpenChange(false);
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent>
        <form
          className="grid gap-6"
          onSubmit={(event) => {
            event.preventDefault();
            void save();
          }}
        >
          <DialogHeader>
            <DialogTitle>Rename project</DialogTitle>
            <DialogDescription>
              Shown on all your devices. Leave empty to use the default name.
            </DialogDescription>
          </DialogHeader>
          <div className="flex flex-col gap-2">
            <label htmlFor="rename-root-name" className="text-sm">
              Name
            </label>
            <Input
              id="rename-root-name"
              aria-describedby={invalid ? "rename-root-name-error" : undefined}
              aria-invalid={invalid}
              value={name}
              onChange={(event) => setName(event.target.value)}
              onFocus={(event) => event.currentTarget.select()}
              autoFocus
              autoComplete="off"
              spellCheck={false}
              disabled={writeDisabled || saving}
            />
            {invalid ? (
              <p id="rename-root-name-error" className="text-xs text-destructive">
                {`Use at most ${MAX_NAME} characters.`}
              </p>
            ) : null}
          </div>
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              disabled={saving}
              onClick={() => onOpenChange(false)}
            >
              Cancel
            </Button>
            <Button
              type="submit"
              disabled={saving || writeDisabled || invalid || unchanged}
            >
              {saving ? "Saving…" : "Save"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
