import { errorMessage } from "./errors";
import { anotherComputer } from "./os";
import { call, on, type UnlistenFn } from "./tauri-gate";

/** Mirrors `engine::RootStatus` (`#[serde(tag = "kind", content = "detail")]`). */
export type RootStatus =
  | { kind: "Synced" }
  | { kind: "Conflicts"; detail: number }
  | { kind: "Checking" }
  | { kind: "Pending" }
  | { kind: "Retrying" }
  | { kind: "RootMissing" }
  | { kind: "GitMissing" }
  | { kind: "Error"; detail: string };

/** Mirrors `cloud::UploadState` (`#[serde(tag = "kind", content = "detail")]`). */
export type UploadState =
  | { kind: "Uploaded" }
  | { kind: "Uploading"; detail: number }
  | { kind: "Unknown" };

/** Mirrors `state::RootRow` (snake_case fields, no rename). */
export type RootRow = {
  slug: string;
  path: string;
  name: string;
  is_agent: boolean;
  linked: boolean;
  status: RootStatus;
  /** Opaque per-root change key; `null` or absent means no information. */
  rev?: string | null;
  /** Incoming changes waiting in the root's held ledger for an unlock. */
  held?: number;
  /**
   * Non-blocking report lines (Windows): names this computer cannot hold
   * and peer changes waiting on them. Absent means none.
   */
  notices?: string[];
};

/** Mirrors `commands::LinkableRow` (snake_case fields, no rename). */
export type LinkableRow = {
  slug: string;
  display_name: string;
  is_agent: boolean;
};

/** Mirrors `engine::FileSync` (no rename_all — PascalCase variants). */
export type FileSync = "Synced" | "TooLarge" | "Pending" | "Held";

/** Mirrors `project::Sensitivity` (`rename_all = "camelCase"`). */
export type Sensitivity = "secret" | "tokenHint";

/** Mirrors `engine::TrackedFile` (snake_case fields, no rename). */
export type TrackedFile = {
  rel: string;
  bytes: number;
  state: FileSync;
  sensitivity: Sensitivity | null;
};

/** Mirrors `engine::EntryKind` (`rename_all = "lowercase"`). */
export type EntryKind = "file" | "directory";

/** Mirrors `engine::EntryView` (`rename_all = "camelCase"`). */
export type EntryView = {
  key: string;
  kind: EntryKind;
  covering: string[];
};

/** Mirrors `commands::PickerRow` (no rename). */
export type PickerRow = {
  name: string;
  kind: string;
  rel: string;
  sensitivity: Sensitivity | null;
  /** Under the include-list and not ignored. */
  included: boolean;
};

/** Mirrors `commands::SkippedFileDto` (snake_case fields). */
export type SkippedFileDto = {
  rel: string;
  bytes: number;
};

/** Mirrors `commands::InspectedEntryDto` (snake_case fields). */
export type InspectedEntryDto = {
  kind: EntryKind;
  bytes: number;
  folder_limit: number;
  confirmation_required: boolean;
  skipped_too_large: SkippedFileDto[];
  sensitivity: Sensitivity | null;
  secret_descendants: string[];
  secret_descendants_more: boolean;
};

/** Mirrors `commands::ImportAgentFailureDto` (snake_case fields). */
export type ImportAgentFailureDto = {
  path: string;
  message: string;
};

/** Mirrors `commands::ImportAgentsDto`. */
export type ImportAgentsDto = {
  added: string[];
  failed: ImportAgentFailureDto[];
};

/** Mirrors `commands::TrackResultDto` (`tag = "outcome"`, snake_case). */
export type TrackResultDto =
  | { outcome: "done" }
  | { outcome: "confirm_sensitive"; paths: string[]; more: boolean }
  | {
      outcome: "needs_confirmation";
      bytes: number;
      folder_limit: number;
      confirmation_required: boolean;
      skipped_too_large: SkippedFileDto[];
    };

/** Mirrors `engine::ConflictView` (`rename_all = "camelCase"`). */
export type ConflictView = {
  live: string;
  sibling: string;
  loserId8: string;
  loserName: string;
  loserIsMe: boolean;
};

/** Mirrors `commands::FileContent` (snake_case fields). */
export type FileContent = {
  text: string | null;
  binary: boolean;
  too_large: boolean;
  bytes_len: number;
};

/** Mirrors `state::StatusPayload`. */
export type StatusPayload = {
  roots: RootRow[];
  error: string | null;
  /** App-wide non-blocking report lines (Windows). Absent means none. */
  notices?: string[];
};

/** Mirrors `commands::DeviceRow`. `last_seen` is Unix seconds. */
export type DeviceRow = {
  id: string;
  name: string;
  projects: number;
  last_seen: number | null;
  is_me: boolean;
};

/** Mirrors `commands::SiblingDto` (snake_case fields). */
export type SiblingDto = {
  path: string;
  device_name: string;
  is_me: boolean;
  text: string | null;
  bytes_len: number;
};

/** Mirrors `commands::ResolutionDto` (snake_case fields). */
export type ResolutionDto = {
  slug: string;
  live: string;
  live_text: string | null;
  binary: boolean;
  live_bytes_len: number;
  siblings: SiblingDto[];
  /** Secret by pattern, or a side's staged blob is an envelope. */
  secret: boolean;
};

/** Mirrors `commands::ResolveResultDto` (`tag = "outcome"`, lowercase). */
export type ResolveResultDto =
  | { outcome: "applied" }
  | { outcome: "stale"; refreshed: ResolutionDto }
  | { outcome: "pending" };

/** Mirrors `trash::TrashStatus` (`rename_all = "snake_case"`). */
export type TrashStatus = "not_in_project" | "differs" | "same" | "unknown";

/** Mirrors `trash::TrashFile` (snake_case fields). `status` is null for a removed project. */
export type TrashFile = {
  rel: string;
  bytes: number;
  status: TrashStatus | null;
};

/** Mirrors `trash::TrashPass` (snake_case fields). `path` is the absolute pass folder. */
export type TrashPass = {
  day: string;
  pass: string;
  path: string;
  files: TrashFile[];
};

/** Mirrors `trash::TrashProject` (snake_case fields). `root` is null for a removed project. */
export type TrashProject = {
  slug: string;
  root: string | null;
  passes: TrashPass[];
};

/** Mirrors `engine::HistoryVersion` (snake_case fields). `time` is Unix seconds; `bytes_len` is null in a listing. */
export type HistoryVersion = {
  commit: string;
  time: number;
  device_name: string;
  deleted: boolean;
  bytes_len: number | null;
};

/** Mirrors `engine::DeletedFile` (snake_case fields). `deleted_at` is Unix seconds. */
export type DeletedFile = {
  rel: string;
  commit: string;
  deleted_at: number;
  device_name: string;
};

/** Mirrors `engine::RestoreChoice` (`rename_all = "snake_case"`). */
export type RestoreChoice = "ask" | "replace" | "keep_both";

/** Mirrors `engine::RestoreResult` (`tag = "kind"`, snake_case). */
export type RestoreResult =
  | { kind: "existing"; rels: string[] }
  | {
      kind: "done";
      restored: { from: string; to: string }[];
      unchanged: string[];
      skipped: string[];
      /** Keep both copies outside the include-list, now tracked entries. */
      tracked: string[];
      /** Keep both copies outside the include-list left untracked: sensitive, or the user untracked that path. */
      kept_local: string[];
      /** Adding the copies to the include-list failed after the files were written. */
      track_error: string | null;
    };

/** Mirrors `config::LockPolicy` (`tag = "kind"`, snake_case). */
export type LockPolicy =
  | { kind: "until_quit" }
  | { kind: "on_screen_lock" }
  | { kind: "idle_minutes"; /** 1..=1440 */ minutes: number };

/** The synced `encryption_choice`; `null` = not asked yet on this cloud. */
export type EncryptionChoice = "plain" | "encrypted";

/** Mirrors `commands::EncryptionStatusDto` (snake_case fields, except `pendingChange` and `pendingFrom`). */
export type EncryptionStatus = {
  /** The joined epoch is encrypted (format 2). */
  enabled: boolean;
  unlocked: boolean;
  policy: LockPolicy;
  /** Names of other Macs that may not join an encrypted epoch. */
  outdated_devices: string[];
  /** The re-key / downgrade notice until it is dismissed. */
  notice: string | null;
  choice: EncryptionChoice | null;
  joining: boolean;
  /** The cloud's settings are fully merged and the write gate is open. */
  settings_merged: boolean;
  cloud_has_peer_data: boolean;
  epoch_id: string | null;
  enabled_by: string | null;
  key_cached: boolean;
  /**
   * A newer epoch from another Mac waits for this Mac's approval: a new
   * password (`rekey`) or encryption turned off (`downgrade`). Nothing syncs
   * until then.
   */
  pendingChange?: "rekey" | "downgrade" | null;
  /**
   * Who the waiting epoch claims made it: a device name (`null` when no
   * device of its id is known) and its Unix-seconds `created_at`. Untrusted:
   * always shown as a claim.
   */
  pendingFrom?: PendingFrom | null;
};

/** Mirrors `engine::PendingFrom`. */
export type PendingFrom = {
  name: string | null;
  created_at: number | null;
  /** The claim names this Mac, which did not make the change. Display only. */
  claimsThisMac: boolean;
};

/** Mirrors `engine::Seen`: the cloud state a choice dialog showed. */
export type WipeSeen = {
  epoch_id: string | null;
  choice: EncryptionChoice | null;
};

/** Mirrors `state::SessionPayload` (`dotlore://session`). */
export type SessionPayload = {
  encryption_on: boolean;
  unlocked: boolean;
  notice: string | null;
};

/** Mirrors `commands::OnboardingStateDto`. */
export type OnboardingState = { pending: boolean };

/** Mirrors `commands::LOCKED_ERROR`: a Secret read or write refused while locked. */
export const LOCKED_ERROR = "locked: unlock Dotlore to continue";

/** The backend's locked refusal, bare or after a caller's label prefix. */
export function isLockedError(message: string): boolean {
  return message.endsWith(LOCKED_ERROR);
}

/** Mirrors the start of `engine::ALREADY_DECIDED`: a choice dialog's stale confirm. */
export const ALREADY_DECIDED = "already decided on another Mac";

/** The engine refused a choice because the cloud moved since the dialog opened. */
export function isAlreadyDecided(message: string): boolean {
  return message.startsWith(ALREADY_DECIDED);
}

/** What a closed dialog shows for a stale choice or wipe: a notice, not an error. */
export const CLOUD_CHANGED_NOTICE =
  `The cloud folder changed on ${anotherComputer()} — review and try again`;

/** [`CLOUD_CHANGED_NOTICE`] for an [`isAlreadyDecided`] refusal, else `null`. */
export function cloudChangedNotice(err: unknown): string | null {
  return isAlreadyDecided(errorMessage(err, "")) ? CLOUD_CHANGED_NOTICE : null;
}

/** Not decided yet (README design rule 11): `encrypted` on a plain cloud counts. */
export function undecided(status: EncryptionStatus): boolean {
  return !status.enabled && status.choice !== "plain";
}

/**
 * True once when the tray's "Unlock…" row built this window. Kept out of
 * `@/lib/ipc`, whose closed test mock factories would throw on a new export.
 */
export function takeOpenUnlock(): Promise<boolean> {
  // The tour (demo mode) answers false; the real flag is not consumed.
  return call("take_open_unlock");
}

const unlockRequests = new Set<() => void>();

/**
 * Ask the hosted unlock dialog to open: every Unlock button, and a write that
 * met a locked refusal (`run` / `runTask`). Kept out of `@/lib/ipc` for the
 * same reason as `takeOpenUnlock`.
 */
export function requestUnlockDialog(): void {
  for (const listener of unlockRequests) listener();
}

/** The hosted `UnlockDialog` subscribes; returns the unsubscribe. */
export function onUnlockRequest(listener: () => void): () => void {
  unlockRequests.add(listener);
  return () => {
    unlockRequests.delete(listener);
  };
}

/**
 * `dotlore://open-unlock`, from the tray's "Unlock…" row. A click during the
 * tour is held until it ends (the tray sets no take-once flag while the
 * window exists).
 */
export function listenOpenUnlock(handler: () => void): Promise<UnlistenFn> {
  return on("dotlore://open-unlock", () => handler(), { catchUp: true });
}

/** Mirrors `state::OpenView`: what a tray status row asks the window for. */
export type OpenView = { kind: "conflict"; slug: string } | { kind: "errors" };

/**
 * The view, once, when a tray status row built this window. Kept out of
 * `@/lib/ipc` for the same reason as `takeOpenUnlock`.
 */
export function takeOpenView(): Promise<OpenView | null> {
  // The tour (demo mode) answers null; the real view is not consumed.
  return call("take_open_view");
}

/**
 * `dotlore://open-view`, from the tray's "N conflicts…" and "Sync stopped
 * in N projects…" rows. A click during the tour is held until it ends.
 */
export function listenOpenView(handler: (view: OpenView) => void): Promise<UnlistenFn> {
  return on<OpenView>("dotlore://open-view", handler, { catchUp: true });
}
