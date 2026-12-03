import { useEffect, useState } from "react";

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
import { useRoots } from "@/lib/roots";
import { isReservedSlug, isValidSlug } from "@/lib/slug";
import { computer, computers } from "@/lib/os";

type AddRootDialogProps = {
  path: string;
  defaultSlug: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
};

export function AddRootDialog({
  path,
  defaultSlug,
  open,
  onOpenChange,
}: AddRootDialogProps) {
  const { addProject, locked } = useRoots();
  const [slug, setSlug] = useState(defaultSlug);
  const [closing, setClosing] = useState(false);

  useEffect(() => {
    if (!open) return;
    setSlug(defaultSlug);
    setClosing(false);
  }, [open, defaultSlug]);

  const trimmed = slug.trim();
  const wellFormed = isValidSlug(trimmed);
  const reserved = wellFormed && isReservedSlug(trimmed);
  const valid = wellFormed && !reserved;

  function submit() {
    if (!valid || closing) return;
    setClosing(true);
    onOpenChange(false);
    void addProject(path, trimmed);
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent>
        <form
          className="grid gap-6"
          onSubmit={(event) => {
            event.preventDefault();
            void submit();
          }}
        >
          <DialogHeader>
            <DialogTitle>Add to Dotlore</DialogTitle>
            <DialogDescription>
              Syncs{" "}
              <span className="font-mono break-all text-foreground">{path}</span>{" "}
              {`between your ${computers()}.`}
            </DialogDescription>
          </DialogHeader>
          <div className="flex flex-col gap-2">
            <label id="add-root-slug-label" htmlFor="add-root-slug" className="text-sm">
              Cloud name
            </label>
            <Input
              id="add-root-slug"
              aria-describedby={valid ? "add-root-slug-hint" : "add-root-slug-hint add-root-slug-error"}
              aria-invalid={!valid}
              value={slug}
              onChange={(event) => setSlug(event.target.value)}
              autoComplete="off"
              spellCheck={false}
              disabled={locked || closing}
            />
            <p id="add-root-slug-hint" className="text-xs text-muted-foreground">
              {`The same name on every ${computer()} links the same project.`}
            </p>
            {valid ? null : (
              <p id="add-root-slug-error" className="text-xs text-destructive">
                {reserved
                  ? "This name is reserved. Pick another cloud name."
                  : "Use lowercase letters, digits and single hyphens, with no hyphen at the start or end."}
              </p>
            )}
          </div>
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              disabled={closing}
              onClick={() => onOpenChange(false)}
            >
              Cancel
            </Button>
            <Button type="submit" disabled={closing || !valid}>
              Add
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
