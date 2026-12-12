import { revealItemInDir } from "@tauri-apps/plugin-opener";
import { X } from "lucide-react";
import { useRef, useState } from "react";

import {
  MoveRenamePrompt,
  renameOffer,
  type MoveRenameOffer,
} from "@/components/main/MoveRenamePrompt";
import { shortenPath } from "@/components/main/RootCard";
import { RemoveRootAlert } from "@/components/sidebar/RemoveRootAlert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { ScrollArea } from "@/components/ui/scroll-area";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { friendlyError, visibleSyncError } from "@/lib/errors";
import {
  BLOCKED,
  clearErrors,
  dismissError,
  recoverRoot,
  relocateRoot,
  removeRoot,
  syncNow,
  type ErrorLogEntry,
} from "@/lib/ipc";
import { compareRoots } from "@/lib/order";
import { anotherComputer, gitMissingRemedy, thisComputer } from "@/lib/os";
import { pickLocalPath } from "@/lib/pick";
import { hasError, useRoots, useSyncing } from "@/lib/roots";
import type { RootRow } from "@/lib/types";

/** What went wrong, in the engine's own words where it has them. */
function errorTitle(row: RootRow): string {
  switch (row.status.kind) {
    case "RootMissing":
      return "Folder missing";
    case "GitMissing":
      return "git not found";
    default:
      return "Sync stopped";
  }
}

function errorRemedy(row: RootRow): string {
  switch (row.status.kind) {
    case "RootMissing":
      if (!row.is_agent) {
        return "The project folder was moved or deleted. If it moved, choose its new folder. Otherwise put it back at this path and retry. Its synced files stay in the cloud either way.";
      }
      return "The project folder was moved or deleted. Put it back at this path and retry. If it moved, unlink it, then link it again from its new location in the sidebar. Its synced files stay in the cloud either way.";
    case "GitMissing":
      return gitMissingRemedy();
    default:
      return `Do what the message asks, then retry. If ${thisComputer()}'s copy is out of date or damaged, for example after ${anotherComputer()} wiped the cloud data, Recover rebuilds it from the cloud.`;
  }
}

function ErrorItem({
  row,
  onRelocated,
}: {
  row: RootRow;
  /** Called after a successful move, before the roots refresh. */
  onRelocated?: (row: RootRow, path: string) => void;
}) {
  const { selectRoot, refreshRoots, locked, seeding } = useRoots();
  const syncing = useSyncing();
  const writeDisabled = locked || seeding.some((item) => item.slug === row.slug);
  const [removeOpen, setRemoveOpen] = useState(false);
  // Held through `refreshRoots()`: a second `remove_root` would hide the project.
  const unlinkingRef = useRef(false);
  const [unlinking, setUnlinking] = useState(false);
  const relocatingRef = useRef(false);
  const [relocating, setRelocating] = useState(false);

  /** Back to an unlinked row: the project stays on Dotlore, ready to link. */
  async function handleUnlink() {
    if (writeDisabled || unlinkingRef.current) return;
    unlinkingRef.current = true;
    setUnlinking(true);
    try {
      if ((await removeRoot(row.slug)) === BLOCKED) return;
      await refreshRoots();
    } catch {
      // Banner is set by `runTask()`.
    } finally {
      unlinkingRef.current = false;
      setUnlinking(false);
    }
  }

  /** Relink the slug onto the folder the project moved to. */
  async function handleRelocate() {
    if (writeDisabled || relocatingRef.current) return;
    relocatingRef.current = true;
    try {
      const path = await pickLocalPath();
      if (path === null) return;
      setRelocating(true);
      if ((await relocateRoot(row.slug, path)) === BLOCKED) return;
      onRelocated?.(row, path);
      await refreshRoots();
    } catch {
      // Banner is set by `runTask()`.
    } finally {
      relocatingRef.current = false;
      setRelocating(false);
    }
  }

  async function handleRecover() {
    if (writeDisabled) return;
    try {
      if ((await recoverRoot(row.slug)) === BLOCKED) return;
      await refreshRoots();
    } catch {
      // Banner is set by `runTask()`.
    }
  }

  return (
    <li className="flex flex-col gap-3 rounded-2xl bg-card px-4 py-3.5 ring-1 ring-foreground/20 dark:ring-foreground/10">
      <div className="flex min-w-0 flex-col gap-1">
        <span className="flex min-w-0 items-center gap-2">
          <span aria-hidden className="size-2.5 shrink-0 rounded-full bg-status-error" />
          <span className="truncate font-medium text-foreground">{row.name}</span>
          {row.is_agent ? (
            <Badge variant="secondary" className="shrink-0 font-normal">
              Agent
            </Badge>
          ) : null}
          <span className="shrink-0 text-sm text-status-error">{errorTitle(row)}</span>
        </span>
        <span className="truncate font-path text-muted-foreground" title={row.path}>
          {shortenPath(row.path)}
        </span>
      </div>
      {row.status.kind === "Error" && (
        <p className="rounded-lg bg-muted px-3 py-2 font-path text-xs break-words whitespace-pre-wrap text-foreground select-text">
          {row.status.detail}
        </p>
      )}
      <p className="text-sm text-muted-foreground">{errorRemedy(row)}</p>
      <div className="flex flex-wrap gap-2">
        <Button variant="outline" size="sm" onClick={() => selectRoot(row.slug)}>
          Open project
        </Button>
        {row.status.kind !== "RootMissing" && (
          <Button
            variant="outline"
            size="sm"
            onClick={() => {
              void revealItemInDir(row.path).catch(() => {
                // Path missing or the file manager is unavailable.
              });
            }}
          >
            Go to location
          </Button>
        )}
        <Button
          variant="outline"
          size="sm"
          disabled={writeDisabled || syncing}
          onClick={() => {
            void syncNow().catch(() => {
              // Banner is set by `run()`.
            });
          }}
        >
          Retry sync
        </Button>
        {row.status.kind === "Error" && (
          <Button
            variant="outline"
            size="sm"
            disabled={writeDisabled}
            onClick={() => void handleRecover()}
          >
            Recover
          </Button>
        )}
        {row.status.kind === "RootMissing" && (
          <>
            {!row.is_agent && (
              <Tooltip>
                <TooltipTrigger
                  render={
                    <Button
                      variant="outline"
                      size="sm"
                      disabled={writeDisabled || relocating}
                      onClick={() => void handleRelocate()}
                    />
                  }
                >
                  Choose new folder…
                </TooltipTrigger>
                <TooltipContent>
                  Pick the folder this project moved to. Syncing goes on from there.
                </TooltipContent>
              </Tooltip>
            )}
            <Tooltip>
              <TooltipTrigger
                render={
                  <Button
                    variant="outline"
                    size="sm"
                    disabled={writeDisabled || unlinking}
                    onClick={() => void handleUnlink()}
                  />
                }
              >
                Unlink
              </TooltipTrigger>
              <TooltipContent>
                {`Stop syncing on ${thisComputer()}. The project stays on Dotlore, ready to link to a folder.`}
              </TooltipContent>
            </Tooltip>
            <Tooltip>
              <TooltipTrigger
                render={
                  <Button
                    variant="outline"
                    size="sm"
                    disabled={writeDisabled}
                    onClick={() => setRemoveOpen(true)}
                    className="text-destructive hover:text-destructive"
                  />
                }
              >
                Remove from Dotlore
              </TooltipTrigger>
              <TooltipContent>
                {`Stop syncing and hide the project on ${thisComputer()}. The cloud copy stays.`}
              </TooltipContent>
            </Tooltip>
          </>
        )}
      </div>
      {row.status.kind === "RootMissing" && (
        <RemoveRootAlert
          slug={row.slug}
          name={row.name}
          open={removeOpen}
          onOpenChange={setRemoveOpen}
        />
      )}
    </li>
  );
}

/** The last sync cycle's failure: plain copy, with the engine's words one click away. */
function SyncErrorItem({ raw }: { raw: string }) {
  const { title, detail } = friendlyError(raw);
  return (
    <li className="flex flex-col gap-2 rounded-2xl bg-card px-4 py-3.5 ring-1 ring-foreground/20 dark:ring-foreground/10">
      <span className="flex min-w-0 items-center gap-2">
        <span aria-hidden className="size-2.5 shrink-0 rounded-full bg-status-error" />
        <span className="min-w-0 font-medium break-words text-foreground">{title}</span>
      </span>
      <details className="text-sm text-muted-foreground">
        <Tooltip>
          <TooltipTrigger
            render={
              <summary aria-label="Details" className="w-fit cursor-default select-none" />
            }
          >
            Details
          </TooltipTrigger>
          <TooltipContent>Details</TooltipContent>
        </Tooltip>
        <p className="mt-2 rounded-lg bg-muted px-3 py-2 font-path text-xs break-words whitespace-pre-wrap text-foreground select-text">
          {detail}
        </p>
      </details>
    </li>
  );
}

function CommandErrorItem({ entry }: { entry: ErrorLogEntry }) {
  return (
    <li className="flex items-start gap-3 rounded-2xl bg-card px-4 py-3.5 ring-1 ring-foreground/20 dark:ring-foreground/10">
      <div className="flex min-w-0 flex-1 flex-col gap-1">
        <p className="font-path text-xs break-words whitespace-pre-wrap text-foreground select-text">
          {entry.message}
        </p>
        <time
          className="text-sm text-muted-foreground"
          dateTime={new Date(entry.at).toISOString()}
        >
          {new Date(entry.at).toLocaleTimeString()}
        </time>
      </div>
      <Tooltip>
        <TooltipTrigger
          render={
            <Button
              variant="ghost"
              size="icon-xs"
              className="shrink-0 text-muted-foreground"
              aria-label="Dismiss"
              onClick={() => dismissError(entry.id)}
            />
          }
        >
          <X aria-hidden />
        </TooltipTrigger>
        <TooltipContent>Dismiss</TooltipContent>
      </Tooltip>
    </li>
  );
}

/** A root's report lines, as the engine wrote them. Never an error: no status, no actions. */
function NoticeItem({ row }: { row: RootRow }) {
  return (
    <li className="flex flex-col gap-3 rounded-2xl bg-card px-4 py-3.5 ring-1 ring-foreground/20 dark:ring-foreground/10">
      <div className="flex min-w-0 flex-col gap-1">
        <span className="flex min-w-0 items-center gap-2">
          <span className="truncate font-medium text-foreground">{row.name}</span>
          {row.is_agent ? (
            <Badge variant="secondary" className="shrink-0 font-normal">
              Agent
            </Badge>
          ) : null}
        </span>
        <span className="truncate font-path text-muted-foreground" title={row.path}>
          {shortenPath(row.path)}
        </span>
      </div>
      <ul className="flex flex-col gap-1.5">
        {row.notices?.map((line, i) => (
          <li
            // The engine does not promise distinct lines: key by position.
            key={i}
            className="rounded-lg bg-muted px-3 py-2 font-path text-xs break-words text-foreground select-text"
          >
            {line}
          </li>
        ))}
      </ul>
    </li>
  );
}

function AppNoticeItem({ message }: { message: string }) {
  return (
    <li className="rounded-2xl bg-card px-4 py-3.5 ring-1 ring-foreground/20 dark:ring-foreground/10">
      <p className="text-sm break-words text-foreground select-text">{message}</p>
    </li>
  );
}

export function ErrorsPanel() {
  const { roots, commandErrors, providerDir, error, appNotices = [] } = useRoots();
  const rows = roots.filter(hasError).sort(compareRoots);
  const syncError = visibleSyncError(providerDir, error);
  const noticed = roots
    .filter((row) => row.linked && (row.notices?.length ?? 0) > 0)
    .sort(compareRoots);
  const notices = noticed.length > 0 || appNotices.length > 0;
  // Held here, not in `ErrorItem`: the relocated row leaves the list on refresh.
  const [offer, setOffer] = useState<MoveRenameOffer | null>(null);

  const prompt = <MoveRenamePrompt offer={offer} onDone={() => setOffer(null)} />;

  if (syncError === null && rows.length === 0 && commandErrors.length === 0 && !notices) {
    return (
      <>
        {prompt}
        <div className="flex h-full items-center justify-center px-6">
          <p className="text-center text-muted-foreground">No errors.</p>
        </div>
      </>
    );
  }

  return (
    <>
      {prompt}
      <ScrollArea className="h-full">
        <div className="flex flex-col gap-6 p-6">
          {syncError !== null && (
            <section className="flex flex-col gap-3">
              <h2 className="text-label text-muted-foreground">Sync</h2>
              <ul className="flex flex-col gap-3">
                <SyncErrorItem raw={syncError} />
              </ul>
            </section>
          )}
          {rows.length > 0 && (
            <section className="flex flex-col gap-3">
              <h2 className="text-label text-muted-foreground">Projects</h2>
              <ul className="flex flex-col gap-3">
                {rows.map((row) => (
                  <ErrorItem
                    key={row.slug}
                    row={row}
                    onRelocated={(moved, path) => {
                      const newName = renameOffer(moved.name, path);
                      if (newName) {
                        setOffer({ slug: moved.slug, previousName: moved.name, newName });
                      }
                    }}
                  />
                ))}
              </ul>
            </section>
          )}
          {notices && (
            <section className="flex flex-col gap-3">
              <h2 className="text-label text-muted-foreground">Notices</h2>
              <ul className="flex flex-col gap-3">
                {appNotices.map((message, i) => (
                  // Distinct lines are not promised: key by position.
                  <AppNoticeItem key={i} message={message} />
                ))}
                {noticed.map((row) => (
                  <NoticeItem key={row.slug} row={row} />
                ))}
              </ul>
            </section>
          )}
          {commandErrors.length > 0 && (
            <section className="flex flex-col gap-3">
              <div className="flex items-center justify-between gap-2">
                <h2 className="text-label text-muted-foreground">Recent errors</h2>
                <Button variant="ghost" size="xs" onClick={() => clearErrors()}>
                  Clear all
                </Button>
              </div>
              <ul className="flex flex-col gap-3">
                {commandErrors.map((entry) => (
                  <CommandErrorItem key={entry.id} entry={entry} />
                ))}
              </ul>
            </section>
          )}
        </div>
      </ScrollArea>
    </>
  );
}
