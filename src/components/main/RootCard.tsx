import { useState } from "react";
import { Pencil, Star, Trash2 } from "lucide-react";

import { RemoveRootAlert } from "@/components/sidebar/RemoveRootAlert";
import { RenameRootDialog } from "@/components/sidebar/RenameRootDialog";
import { formatBytes } from "@/components/tree/entries";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { isWindowsPath } from "@/lib/path";
import { useRoots } from "@/lib/roots";
import type { RootRow, RootStatus } from "@/lib/types";
import { cn } from "@/lib/utils";

function statusDotClass(kind: RootStatus["kind"]): string {
  switch (kind) {
    case "Synced":
      return "bg-status-synced";
    case "Conflicts":
      return "bg-status-conflict";
    case "Checking":
    case "Pending":
    case "Retrying":
      return "bg-status-pending";
    case "RootMissing":
    case "GitMissing":
    case "Error":
      return "bg-status-error";
  }
}

export function statusAria(status: RootStatus): string {
  switch (status.kind) {
    case "Synced":
      return "Synced";
    case "Conflicts":
      return status.detail === 1 ? "1 conflict" : `${status.detail} conflicts`;
    case "Checking":
      return "Syncing…";
    case "Pending":
      return "Waiting for cloud files";
    case "Retrying":
      return "Files changed during sync — retrying";
    case "RootMissing":
      return "Folder missing";
    case "GitMissing":
      return "git not found";
    case "Error":
      return "Error";
  }
}

/**
 * `~/dir/.../leaf` — keep first dir after home and the last segment.
 * A Windows path keeps its own separator: `~\dir\...\leaf`.
 */
export function shortenPath(path: string): string {
  if (isWindowsPath(path)) {
    const tilde = path.replace(/^[A-Za-z]:\\Users\\[^\\]+/i, "~");
    const parts = tilde.split(/[/\\]/).filter((p) => p.length > 0);
    if (parts.length <= 3) return tilde;
    return `${parts[0]}\\${parts[1]}\\...\\${parts[parts.length - 1]}`;
  }
  const tilde = path.replace(/^\/(?:Users|home)\/[^/]+/, "~");
  const parts = tilde.split("/").filter((p) => p.length > 0);
  if (parts.length <= 3) return tilde;
  return `${parts[0]}/${parts[1]}/.../${parts[parts.length - 1]}`;
}

type RootCardProps = {
  row: RootRow;
};

export function RootCard({ row }: RootCardProps) {
  const {
    trackedBySlug,
    starredSlugs,
    selectRoot,
    openFirstConflict,
    toggleStar,
    locked,
    seeding,
  } = useRoots();
  const starred = starredSlugs.includes(row.slug);
  const starLabel = starred ? "Unstar" : "Star";
  const tracked = trackedBySlug[row.slug];
  const fileCount = tracked?.files ?? 0;
  const trackedBytes = tracked?.bytes ?? 0;
  const [removeOpen, setRemoveOpen] = useState(false);
  const [renameOpen, setRenameOpen] = useState(false);
  const conflicts = row.status.kind === "Conflicts" ? row.status.detail : 0;
  const seedingThis = seeding.some((item) => item.slug === row.slug);

  return (
    <div
      className={cn(
        "flex flex-col overflow-hidden rounded-2xl bg-card ring-1 ring-foreground/20 dark:ring-foreground/10",
        "transition-[box-shadow] duration-[var(--dur-short)] ease-[var(--ease-out)]",
        "hover:ring-foreground/30 dark:hover:ring-foreground/15",
      )}
    >
      <button
        type="button"
        onClick={() => selectRoot(row.slug, { focusSidebar: true })}
        className="flex flex-col gap-2 px-4 py-3.5 text-left"
      >
        <span className="flex min-w-0 items-center gap-2">
          <span className="truncate font-medium text-foreground">{row.name}</span>
          {row.is_agent ? (
            <Badge variant="secondary" className="shrink-0 font-normal">
              Agent
            </Badge>
          ) : null}
        </span>
        <span
          className="truncate font-path text-muted-foreground"
          title={row.path}
        >
          {shortenPath(row.path)}
        </span>
      </button>
      <footer className="flex items-center gap-3 border-t border-border px-4 py-2.5 text-xs">
        <span
          aria-label={statusAria(row.status)}
          className="flex min-w-0 flex-1 items-center gap-2.5 text-muted-foreground"
        >
          {conflicts > 0 ? (
            <Tooltip>
              <TooltipTrigger
                render={
                  <button
                    type="button"
                    aria-label={statusAria(row.status)}
                    onClick={() => openFirstConflict(row.slug)}
                    className="flex items-center gap-2 hover:text-foreground"
                  />
                }
              >
                <span
                  aria-hidden
                  className={cn(
                    "size-2 shrink-0 rounded-full",
                    statusDotClass(row.status.kind),
                  )}
                />
                <Badge
                  variant="secondary"
                  className="h-5 min-w-5 px-1.5 text-xs tabular-nums"
                >
                  {conflicts}
                </Badge>
              </TooltipTrigger>
              <TooltipContent>{statusAria(row.status)}</TooltipContent>
            </Tooltip>
          ) : (
            <span
              aria-hidden
              className={cn(
                "size-2 shrink-0 rounded-full",
                statusDotClass(row.status.kind),
              )}
            />
          )}
          <span className="tabular-nums">
            {fileCount} {fileCount === 1 ? "file" : "files"}
            {" · "}
            {formatBytes(trackedBytes)}
          </span>
        </span>
        <div className="flex shrink-0 items-center gap-0.5">
          <Tooltip>
            <TooltipTrigger
              render={
                <button
                  type="button"
                  aria-label={starLabel}
                  aria-pressed={starred}
                  onClick={() => toggleStar(row.slug)}
                  className={cn(
                    "rounded-md p-1.5 text-muted-foreground transition-colors duration-[var(--dur-short)] ease-[var(--ease-out)] hover:text-foreground",
                    starred && "text-foreground",
                  )}
                />
              }
            >
              <Star
                aria-hidden
                className={cn("size-3", starred && "fill-current")}
              />
            </TooltipTrigger>
            <TooltipContent>{starLabel}</TooltipContent>
          </Tooltip>
          {row.is_agent ? null : (
            <Tooltip>
              <TooltipTrigger
                render={
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon-xs"
                    disabled={locked || seedingThis}
                    aria-label="Rename project"
                    onClick={() => setRenameOpen(true)}
                    className="text-muted-foreground hover:text-foreground"
                  />
                }
              >
                <Pencil aria-hidden />
              </TooltipTrigger>
              <TooltipContent>Rename project</TooltipContent>
            </Tooltip>
          )}
          <Tooltip>
            <TooltipTrigger
              render={
                <Button
                  type="button"
                  variant="ghost"
                  size="icon-xs"
                  disabled={locked || seedingThis}
                  aria-label="Remove from Dotlore"
                  onClick={() => setRemoveOpen(true)}
                  className="text-muted-foreground hover:text-destructive"
                />
              }
            >
              <Trash2 aria-hidden />
            </TooltipTrigger>
            <TooltipContent>Remove from Dotlore</TooltipContent>
          </Tooltip>
        </div>
      </footer>
      <RemoveRootAlert
        slug={row.slug}
        name={row.name}
        open={removeOpen}
        onOpenChange={setRemoveOpen}
      />
      {row.is_agent ? null : (
        <RenameRootDialog
          slug={row.slug}
          current={row.name}
          open={renameOpen}
          onOpenChange={setRenameOpen}
          writeDisabled={locked}
        />
      )}
    </div>
  );
}
