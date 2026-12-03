import { useEffect, useRef, useState } from "react";
import { Loader2, LockKeyhole, RefreshCw } from "lucide-react";

import { useEncryptionSession } from "@/components/settings/EncryptionSettings";
import { formatBytes } from "@/components/tree/entries";
import { Button } from "@/components/ui/button";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { uniqueConflictRels } from "@/lib/conflicts";
import { visibleSyncError } from "@/lib/errors";
import { cloudUpload, conflicts as fetchConflicts, syncNow } from "@/lib/ipc";
import { thisComputer } from "@/lib/os";
import { useRoots, useSyncing, useTaskLabel, type SeedingRoot } from "@/lib/roots";
import {
  requestUnlockDialog,
  type RootRow,
  type RootStatus,
  type UploadState,
} from "@/lib/types";
import { cn } from "@/lib/utils";

type Aggregate = {
  glyph: "dot" | "warn" | "spin" | "error" | "held";
  color: string;
  text: string;
};

function addingLabel(seeding: SeedingRoot[]): string {
  const first = seeding[0];
  if (seeding.length === 1 && first) return `Adding files to ${first.name}…`;
  return `Adding files to ${seeding.length} projects…`;
}

function conflictCount(status: RootStatus): number {
  return status.kind === "Conflicts" ? status.detail : 0;
}

/** "1 change waiting for unlock", "N changes waiting for unlock". */
function heldLabel(held: number): string {
  return `${held} ${held === 1 ? "change" : "changes"} waiting for unlock`;
}

const LOCKED_LABEL = "Encryption is on — locked. Unlock Dotlore";
const PREV_FILE_LABEL = "Previous conflicted file";
const NEXT_FILE_LABEL = "Next conflicted file";

const UNKNOWN_UPLOAD: UploadState = { kind: "Unknown" };
const UPLOAD_POLL_MS = 5000;

/**
 * Each probe lists every bundle of every root, and the cloud folder only
 * grows, so ask again only after the last answer came back, and only while
 * the provider is still uploading. Returns a cancel function.
 */
export function pollUpload(
  fetch: () => Promise<UploadState>,
  onState: (state: UploadState) => void,
): () => void {
  let cancelled = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const probe = () => {
    void fetch()
      .catch(() => UNKNOWN_UPLOAD)
      .then((state) => {
        if (cancelled) return;
        onState(state);
        if (state.kind === "Uploading") timer = setTimeout(probe, UPLOAD_POLL_MS);
      });
  };
  probe();
  return () => {
    cancelled = true;
    clearTimeout(timer);
  };
}

/** Old `window.rs` ~970–997 priority. */
export function aggregateStatus(
  providerDir: string | null,
  roots: RootRow[],
  commandErrors: number,
  error: string | null,
  upload: UploadState = UNKNOWN_UPLOAD,
  cycling = false,
  /** Encryption is on and locked: held changes wait for an unlock. */
  locked = false,
): Aggregate {
  if (roots.some((r) => r.status.kind === "GitMissing")) {
    return { glyph: "error", color: "bg-status-error", text: "git not found" };
  }
  if (roots.some((r) => r.status.kind === "RootMissing")) {
    return { glyph: "error", color: "bg-status-error", text: "Folder missing" };
  }
  const errors = roots.filter((r) => r.status.kind === "Error").length + commandErrors;
  if (errors > 0) {
    return {
      glyph: "error",
      color: "bg-status-error",
      text: errors === 1 ? "1 error" : `${errors} errors`,
    };
  }
  if (providerDir === null) {
    return { glyph: "dot", color: "bg-status-pending", text: "No cloud folder set" };
  }
  if (roots.length === 0) {
    return { glyph: "dot", color: "bg-status-pending", text: "Nothing tracked" };
  }
  const conflicts = roots.reduce((n, r) => n + conflictCount(r.status), 0);
  if (conflicts > 0) {
    return {
      glyph: "warn",
      color: "text-status-conflict",
      text: conflicts === 1 ? "1 conflict" : `${conflicts} conflicts`,
    };
  }
  if (roots.some((r) => r.status.kind === "Checking")) {
    // A failed cycle never replaces the placeholder; the error says why.
    return error === null
      ? { glyph: "spin", color: "", text: "Syncing…" }
      : { glyph: "dot", color: "bg-status-pending", text: "Not synced" };
  }
  if (roots.some((r) => r.status.kind === "Retrying")) {
    return {
      glyph: "dot",
      color: "bg-status-pending",
      text: "Files changed during sync — retrying",
    };
  }
  if (roots.some((r) => r.status.kind === "Pending")) {
    return { glyph: "dot", color: "bg-status-pending", text: "Waiting for cloud files" };
  }
  // Unlocked, a held change waits for something else (the unlock pass says why).
  const held = locked ? roots.reduce((n, r) => n + (r.held ?? 0), 0) : 0;
  if (held > 0) {
    return { glyph: "held", color: "text-status-sensitive", text: heldLabel(held) };
  }
  // The last "Synced" is stale while a daemon cycle runs, and clicks wait on it.
  if (cycling) {
    return { glyph: "spin", color: "", text: "Syncing…" };
  }
  // "Synced" is local; the provider may still be uploading.
  if (upload.kind === "Uploading") {
    return { glyph: "dot", color: "bg-status-pending", text: "Uploading to cloud…" };
  }
  if (upload.kind === "Uploaded") {
    return { glyph: "dot", color: "bg-status-synced", text: "Synced to cloud" };
  }
  return { glyph: "dot", color: "bg-status-synced", text: "Synced" };
}

export function Footer() {
  const {
    roots: allRoots,
    providerDir,
    trackedBySlug,
    error,
    busy,
    seeding,
    loadingRoots,
    cycling,
    selectedSlug,
    resolvingRel,
    openResolver,
    showConflicts,
    showErrors,
    commandErrors,
  } = useRoots();
  // Cloud-only projects are optional on this device, not waiting to sync.
  const roots = allRoots.filter((row) => row.linked);
  const syncing = useSyncing();
  const taskLabel = useTaskLabel();
  const encryption = useEncryptionSession();
  const footerError = visibleSyncError(providerDir, error);
  const encryptionLocked = Boolean(encryption?.encryption_on && !encryption.unlocked);
  const [upload, setUpload] = useState<UploadState>(UNKNOWN_UPLOAD);
  const localStatus = aggregateStatus(
    providerDir,
    roots,
    commandErrors.length,
    footerError,
    UNKNOWN_UPLOAD,
    false,
    encryptionLocked,
  );
  const shouldPollUpload = providerDir !== null && localStatus.text === "Synced";
  const status = aggregateStatus(
    providerDir,
    roots,
    commandErrors.length,
    footerError,
    shouldPollUpload ? upload : UNKNOWN_UPLOAD,
    cycling,
    encryptionLocked,
  );
  const tracked = Object.values(trackedBySlug);
  const filesTracked = tracked.reduce((n, stats) => n + stats.files, 0);
  const bytesTracked = tracked.reduce((n, stats) => n + stats.bytes, 0);
  const conflicts = roots.reduce((n, r) => n + conflictCount(r.status), 0);
  const selected = roots.find((row) => row.slug === selectedSlug) ?? null;
  const statusKey = selected ? JSON.stringify(selected.status) : "";

  const inResolver = Boolean(resolvingRel && selectedSlug);
  const [resolverRels, setResolverRels] = useState<string[]>([]);

  useEffect(() => {
    if (!inResolver || !selectedSlug) {
      setResolverRels([]);
      return;
    }
    let cancelled = false;
    void fetchConflicts(selectedSlug)
      .then((views) => {
        if (!cancelled) setResolverRels(uniqueConflictRels(views));
      })
      .catch(() => {
        if (!cancelled) setResolverRels([]);
      });
    return () => {
      cancelled = true;
    };
  }, [inResolver, selectedSlug, statusKey]);

  // A root's rev moves when this Mac published (or merged) a new `main`.
  const revKey = roots.map((row) => `${row.slug}\0${row.rev ?? ""}`).join("\n");
  /** The rev key of the last answer, and whether it said uploading. */
  const probedRef = useRef<{ key: string; uploading: boolean } | null>(null);

  useEffect(() => {
    if (!shouldPollUpload) {
      probedRef.current = null;
      setUpload(UNKNOWN_UPLOAD);
      return;
    }
    // The probe takes the home lock a cycle holds, so it waits the cycle out.
    if (cycling) return;
    // Ask the provider again only after a publish, or to resume an upload
    // poll (or a probe) the cycle cancelled; an unchanged push or cycle end
    // asks nothing.
    const last = probedRef.current;
    if (last?.key === revKey && !last.uploading) return;
    return pollUpload(cloudUpload, (state) => {
      probedRef.current = { key: revKey, uploading: state.kind === "Uploading" };
      setUpload(state);
    });
  }, [shouldPollUpload, cycling, revKey]);

  const navRels =
    !resolvingRel
      ? []
      : resolverRels.length === 0
        ? [resolvingRel]
        : resolverRels.includes(resolvingRel)
          ? resolverRels
          : [resolvingRel, ...resolverRels];
  const resolverIndex = resolvingRel ? navRels.indexOf(resolvingRel) : -1;
  const resolverN = navRels.length;
  const resolverI = resolverIndex >= 0 ? resolverIndex + 1 : 0;
  const canStep = Boolean(selectedSlug && resolvingRel && resolverN > 1);

  function stepConflict(delta: number) {
    if (!selectedSlug || resolverN === 0) return;
    const from = resolverIndex >= 0 ? resolverIndex : 0;
    const next = (from + delta + resolverN) % resolverN;
    const rel = navRels[next];
    if (rel) openResolver(selectedSlug, rel);
  }

  return (
    <footer
      data-tour="footer"
      className="flex h-11 items-center gap-4 border-t border-border px-3 text-[0.8rem] text-muted-foreground"
    >
      <div
        className="flex min-w-0 flex-1 items-center gap-2.5"
        aria-busy={busy || loadingRoots || taskLabel !== null || status.glyph === "spin"}
      >
        {taskLabel ? (
          <>
            <Loader2 className="size-4 shrink-0 animate-spin" aria-hidden />
            <span className="truncate">{taskLabel}</span>
          </>
        ) : seeding.length > 0 ? (
          <>
            <Loader2 className="size-4 shrink-0 animate-spin" aria-hidden />
            <span className="truncate">{addingLabel(seeding)}</span>
          </>
        ) : loadingRoots ? (
          <>
            <Loader2 className="size-4 shrink-0 animate-spin" aria-hidden />
            <span className="truncate">Loading projects…</span>
          </>
        ) : busy ? (
          <>
            <Loader2 className="size-4 shrink-0 animate-spin" aria-hidden />
            <span className="truncate">Working…</span>
          </>
        ) : status.glyph === "warn" ? (
          <Tooltip>
            <TooltipTrigger
              render={
                <Button
                  variant="ghost"
                  size="xs"
                  className="-ml-1.5 min-w-0 gap-2 px-1.5 font-normal"
                  aria-label={`${status.text} — show them`}
                  onClick={showConflicts}
                />
              }
            >
              <span className={cn("shrink-0 leading-none", status.color)} aria-hidden>
                ▲
              </span>
              <span className="truncate">{status.text}</span>
            </TooltipTrigger>
            <TooltipContent>{`${status.text} — show them`}</TooltipContent>
          </Tooltip>
        ) : status.glyph === "held" ? (
          <Tooltip>
            <TooltipTrigger
              render={
                <Button
                  variant="ghost"
                  size="xs"
                  className="-ml-1.5 min-w-0 gap-2 px-1.5 font-normal"
                  aria-label={`${status.text} — unlock Dotlore`}
                  onClick={requestUnlockDialog}
                />
              }
            >
              <LockKeyhole aria-hidden className={cn("size-3.5 shrink-0", status.color)} />
              <span className="truncate">{status.text}</span>
            </TooltipTrigger>
            <TooltipContent>{`${status.text} — unlock Dotlore`}</TooltipContent>
          </Tooltip>
        ) : status.glyph === "spin" ? (
          <Loader2 className="size-4 shrink-0 animate-spin" aria-hidden />
        ) : status.glyph === "error" ? (
          <Tooltip>
            <TooltipTrigger
              render={
                <Button
                  variant="ghost"
                  size="xs"
                  className="-ml-1.5 min-w-0 gap-2.5 px-1.5 font-normal"
                  aria-label={`${status.text} — show details`}
                  onClick={showErrors}
                />
              }
            >
              <span
                className={cn("size-2.5 shrink-0 rounded-full", status.color)}
                aria-hidden
              />
              <span className="truncate">{status.text}</span>
            </TooltipTrigger>
            <TooltipContent>{`${status.text} — show details`}</TooltipContent>
          </Tooltip>
        ) : (
          <span
            className={cn("size-2.5 shrink-0 rounded-full", status.color)}
            aria-hidden
          />
        )}
        {!taskLabel && seeding.length === 0 && !loadingRoots && !busy && status.glyph !== "warn" && status.glyph !== "error" && status.glyph !== "held" && (
          <span className="truncate">{status.text}</span>
        )}
        <Tooltip>
          <TooltipTrigger
            render={
              <Button
                variant="ghost"
                size="icon-xs"
                className="text-muted-foreground"
                disabled={busy || syncing || loadingRoots || providerDir === null}
                aria-busy={syncing || undefined}
                aria-label="Sync now"
                onClick={() => {
                  void syncNow().catch(() => {
                    // Banner is set by `run()`.
                  });
                }}
              />
            }
          >
            <RefreshCw
              className={cn("size-3.5", syncing && "animate-spin")}
              aria-hidden
            />
          </TooltipTrigger>
          <TooltipContent>Sync now</TooltipContent>
        </Tooltip>
        {footerError !== null && (
          <span className="min-w-0 truncate text-destructive" title={footerError}>
            {footerError}
          </span>
        )}
      </div>
      {resolvingRel && selectedSlug ? (
        <div className="flex shrink-0 items-center gap-2 tabular-nums">
          <Tooltip>
            <TooltipTrigger
              render={
                <Button
                  variant="ghost"
                  size="xs"
                  className="text-muted-foreground"
                  disabled={!canStep}
                  aria-label={PREV_FILE_LABEL}
                  onClick={() => stepConflict(-1)}
                />
              }
            >
              ←
            </TooltipTrigger>
            <TooltipContent>{PREV_FILE_LABEL}</TooltipContent>
          </Tooltip>
          <span>
            {resolverI} of {resolverN} conflicts
          </span>
          <Tooltip>
            <TooltipTrigger
              render={
                <Button
                  variant="ghost"
                  size="xs"
                  className="text-muted-foreground"
                  disabled={!canStep}
                  aria-label={NEXT_FILE_LABEL}
                  onClick={() => stepConflict(1)}
                />
              }
            >
              →
            </TooltipTrigger>
            <TooltipContent>{NEXT_FILE_LABEL}</TooltipContent>
          </Tooltip>
        </div>
      ) : (
        <div className="shrink-0 tabular-nums">
          {roots.length === allRoots.length
            ? `${roots.length} ${roots.length === 1 ? "project" : "projects"}`
            : `${roots.length} of ${allRoots.length} ${allRoots.length === 1 ? "project" : "projects"} linked`}{" "}
          · {filesTracked} files tracked ·{" "}
          {formatBytes(bytesTracked)} · {conflicts} conflicts
        </div>
      )}
      {encryptionLocked ? (
        <Tooltip>
          <TooltipTrigger
            render={
              <Button
                variant="ghost"
                size="icon-xs"
                className="shrink-0"
                aria-label={LOCKED_LABEL}
                onClick={requestUnlockDialog}
              />
            }
          >
            <LockKeyhole aria-hidden className="size-3.5 text-status-sensitive" />
          </TooltipTrigger>
          <TooltipContent>{LOCKED_LABEL}</TooltipContent>
        </Tooltip>
      ) : encryption?.encryption_on ? (
        <Tooltip>
          <TooltipTrigger
            render={
              <span
                role="img"
                className="inline-flex shrink-0"
                aria-label={`Encryption is on — unlocked on ${thisComputer()}`}
              />
            }
          >
            <LockKeyhole aria-hidden className="size-3.5 text-status-sensitive" />
          </TooltipTrigger>
          <TooltipContent>
            Encryption is on: sensitive files are encrypted before they go into
            the cloud folder. Unlocked on {thisComputer()}.
          </TooltipContent>
        </Tooltip>
      ) : null}
    </footer>
  );
}
