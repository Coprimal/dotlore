import { isDemoRefusal } from "./demo";
import { errorMessage } from "./errors";
import type { TrackedStats } from "./roots";
import { call, on, type UnlistenFn } from "./tauri-gate";
import {
  isAlreadyDecided,
  isLockedError,
  requestUnlockDialog,
} from "./types";
import type {
  ConflictView,
  DeletedFile,
  DeviceRow,
  EncryptionChoice,
  EncryptionStatus,
  EntryView,
  FileContent,
  HistoryVersion,
  ImportAgentsDto,
  InspectedEntryDto,
  LinkableRow,
  LockPolicy,
  OnboardingState,
  PickerRow,
  ResolutionDto,
  ResolveResultDto,
  RestoreChoice,
  RestoreResult,
  RootRow,
  SessionPayload,
  StatusPayload,
  TrackedFile,
  TrackResultDto,
  TrashProject,
  UploadState,
  WipeSeen,
} from "./types";

/** A pending question before a track batch can continue. */
export type TrackConfirm =
  | { kind: "folder_limit"; rel: string; bytes: number; folderLimit: number }
  | {
      kind: "sensitive";
      rels: string[];
      paths: string[];
      more: boolean;
      canSkip: boolean;
    };

/** Folder-limit prompts answer only `"all"` (Track) or `"cancel"`. */
export type TrackConfirmAnswer = "all" | "skip" | "cancel";

/** Secret paths listed in one sensitive prompt. */
const SENSITIVE_PATH_CAP = 20;

/** One command failure in this session's log. */
export type ErrorLogEntry = { id: number; message: string; at: number };

/** Entries kept in the session log; the oldest drop first. */
const ERROR_LOG_CAP = 50;

export type WorkSnapshot = {
  inflight: number;
  syncing: number;
  banner: string | null;
  /** A background task with its own footer copy. Never counts toward `inflight`. */
  taskLabel: string | null;
  trackConfirm: TrackConfirm | null;
  /** This session's command failures, newest first. */
  errors: ErrorLogEntry[];
};

let inflight = 0;
let syncing = 0;
let banner: string | null = null;
let taskLabel: string | null = null;
let trackConfirm: TrackConfirm | null = null;
let confirmResolve: ((answer: TrackConfirmAnswer) => void) | null = null;
let errorLog: ErrorLogEntry[] = [];
let nextErrorId = 1;
let snapshot: WorkSnapshot = {
  inflight: 0,
  syncing: 0,
  banner: null,
  taskLabel: null,
  trackConfirm: null,
  errors: [],
};
const listeners = new Set<() => void>();

function emit(): void {
  snapshot = {
    inflight,
    syncing,
    banner,
    taskLabel,
    trackConfirm,
    errors: errorLog,
  };
  for (const listener of listeners) listener();
}

function setTaskLabel(label: string | null): void {
  if (taskLabel === label) return;
  taskLabel = label;
  emit();
}

function waitForTrackConfirm(next: TrackConfirm): Promise<TrackConfirmAnswer> {
  trackConfirm = next;
  emit();
  return new Promise((resolve) => {
    confirmResolve = resolve;
  });
}

/** Resolve the paused track confirmation. A second call is a no-op. */
export function answerTrackConfirm(answer: TrackConfirmAnswer): void {
  const resolve = confirmResolve;
  confirmResolve = null;
  trackConfirm = null;
  emit();
  resolve?.(answer);
}

export function subscribeWork(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function getWorkSnapshot(): WorkSnapshot {
  return snapshot;
}

export function setBanner(message: string | null): void {
  if (banner === message) return;
  banner = message;
  emit();
}

/**
 * Log a command failure and show it in the banner. A locked refusal is not
 * a failure: the view that met it offers Unlock instead.
 */
export function reportError(message: string): void {
  if (isLockedError(message) || isDemoRefusal(message)) return;
  const entry = { id: nextErrorId++, message, at: Date.now() };
  errorLog = [entry, ...errorLog].slice(0, ERROR_LOG_CAP);
  banner = message;
  emit();
}

/**
 * A write's failure: a locked refusal opens the unlock dialog instead, and
 * a stale choice (the dialog shows the new state) is not reported.
 */
function reportWriteError(message: string): void {
  if (isLockedError(message)) requestUnlockDialog();
  else if (!isAlreadyDecided(message)) reportError(message);
}

export function dismissError(id: number): void {
  errorLog = errorLog.filter((entry) => entry.id !== id);
  emit();
}

export function clearErrors(): void {
  errorLog = [];
  emit();
}

/**
 * Count in-flight writes; on failure, set the command-error banner. A banner a
 * finished task left behind is not cleared here — the toast dismisses itself.
 */
async function run<T>(op: () => Promise<T>): Promise<T> {
  inflight += 1;
  emit();
  try {
    return await op();
  } catch (err) {
    reportWriteError(errorMessage(err, "Something went wrong"));
    throw err;
  } finally {
    inflight = Math.max(0, inflight - 1);
    emit();
  }
}

/**
 * Returned by [`runTask`] when another task already holds the slot.
 *
 * A symbol, not `null`: Tauri serializes a command returning `()` as `null`,
 * so a `null` sentinel makes a successful void write indistinguishable from
 * a refused one and the caller skips its follow-up refresh.
 */
export const BLOCKED = Symbol("blocked");

/**
 * Run a write in the background: the footer shows `label` with a spinner and
 * the rest of the window stays usable. [`BLOCKED`] when another task already
 * holds the slot.
 */
export async function runTask<T>(
  label: string,
  op: () => Promise<T>,
): Promise<T | typeof BLOCKED> {
  if (taskLabel !== null || confirmResolve !== null) {
    setBanner("Wait for the current task to finish");
    return BLOCKED;
  }
  setTaskLabel(label);
  try {
    return await op();
  } catch (err) {
    reportWriteError(errorMessage(err, "Something went wrong"));
    throw err;
  } finally {
    setTaskLabel(null);
  }
}

/**
 * The configured roots, all `Checking`. `forgetStatus` is only for App's
 * discovery on a fresh page and at the tour's end: the next status push then
 * goes out even when unchanged. Other readers leave it off, or each read
 * forces one extra status emit.
 */
export function listRoots({ forgetStatus = false }: { forgetStatus?: boolean } = {}): Promise<
  RootRow[]
> {
  return forgetStatus ? call("list_roots", { forgetStatus: true }) : call("list_roots");
}

export function trackedFiles(slug: string): Promise<TrackedFile[]> {
  return call("tracked_files", { slug });
}

/** `trackedFiles`' count and byte total, without the file list. */
export function trackedStats(slug: string): Promise<TrackedStats> {
  return call("tracked_stats", { slug });
}

export function readFile(slug: string, rel: string): Promise<FileContent> {
  return call("read_file", { slug, rel });
}

export function conflicts(slug: string): Promise<ConflictView[]> {
  return call("conflicts", { slug });
}

export function openResolution(
  slug: string,
  rel: string,
): Promise<ResolutionDto> {
  return call("open_resolution", { slug, rel });
}

export function closeResolution(slug: string, rel: string): Promise<void> {
  return call("close_resolution", { slug, rel });
}

export function resolveConflict(
  slug: string,
  rel: string,
  discardSiblings: string[],
  content: string,
): Promise<ResolveResultDto | typeof BLOCKED> {
  return runTask(`Resolving ${rel}…`, () =>
    call<ResolveResultDto>("resolve_conflict", {
      slug,
      rel,
      discardSiblings,
      content,
    }),
  );
}

/** Keep one side of a binary conflict. Backend discards every sibling. */
export function resolveBinary(
  slug: string,
  rel: string,
  keep: "live" | "other",
  sibling?: string | null,
): Promise<ResolveResultDto | typeof BLOCKED> {
  return runTask(`Resolving ${rel}…`, () =>
    call<ResolveResultDto>("resolve_binary", {
      slug,
      rel,
      keep,
      sibling: sibling ?? null,
    }),
  );
}

export function providerDir(): Promise<string | null> {
  return call("provider_dir");
}

/** Whether the provider has uploaded this device's cloud files. */
export function cloudUpload(): Promise<UploadState> {
  return call("cloud_upload");
}

/** The provider's `dotlore` folder, or the provider before the first publish. */
export function openCloudFolder(): Promise<void> {
  return call("open_cloud_folder");
}

/** The state dir this app runs on (`DOTLORE_HOME`). */
export function appHome(): Promise<string> {
  return call("app_home");
}

export function openAppHome(): Promise<void> {
  return call("open_app_home");
}

/** Open the local trash: every file sync deleted or overwrote, by day. */
export function openTrash(): Promise<void> {
  return call("open_trash");
}

export function listTrash(): Promise<TrashProject[]> {
  return call("list_trash");
}

export function readTrashFile(
  slug: string,
  day: string,
  pass: string,
  rel: string,
): Promise<FileContent> {
  return call("read_trash_file", { slug, day, pass, rel });
}

/** Restore one file, or the whole pass when `rel` is null. */
export function restoreTrash(
  slug: string,
  day: string,
  pass: string,
  rel: string | null,
  choice: RestoreChoice,
): Promise<RestoreResult | typeof BLOCKED> {
  return runTask("Restoring…", () =>
    call<RestoreResult>("restore_trash", { slug, day, pass, rel, choice }),
  );
}

/** One file's versions in the local staging history, newest first. */
export function fileHistory(slug: string, rel: string): Promise<HistoryVersion[]> {
  return call("file_history", { slug, rel });
}

/** Tracked files absent from the project, with the version that deleted each. */
export function deletedFiles(slug: string): Promise<DeletedFile[]> {
  return call("deleted_files", { slug });
}

export function readHistoryFile(
  slug: string,
  rel: string,
  commit: string,
): Promise<FileContent> {
  return call("read_history_file", { slug, rel, commit });
}

/** Restore one file as it was at `commit`. */
export function restoreHistory(
  slug: string,
  rel: string,
  commit: string,
  choice: RestoreChoice,
): Promise<RestoreResult | typeof BLOCKED> {
  return runTask("Restoring…", () =>
    call<RestoreResult>("restore_history", { slug, rel, commit, choice }),
  );
}

/** Delete one trash copy, or the whole pass when `rel` is null. */
export function deleteTrash(
  slug: string,
  day: string,
  pass: string,
  rel: string | null,
): Promise<void | typeof BLOCKED> {
  return runTask("Deleting…", () =>
    call<void>("delete_trash", { slug, day, pass, rel }),
  );
}

export function emptyTrash(): Promise<void | typeof BLOCKED> {
  return runTask("Emptying trash…", () => call<void>("empty_trash"));
}

/** Delete every dated trash pass before `before` (`YYYY-MM-DD`); resolves to a count. */
export function deleteTrashOlderThan(before: string): Promise<number | typeof BLOCKED> {
  return runTask("Deleting…", () =>
    call<number>("delete_trash_older_than", { before }),
  );
}

export function gitMissing(): Promise<boolean> {
  return call("git_missing");
}

export function syncNow(): Promise<void> {
  syncing += 1;
  emit();
  return run(() => call<void>("sync_now")).finally(() => {
    syncing = Math.max(0, syncing - 1);
    emit();
  });
}

export function setProvider(dir: string): Promise<void | typeof BLOCKED> {
  return runTask("Switching cloud folder…", () =>
    call<void>("set_provider", { dir }),
  );
}

/**
 * Register a project. Does not take the global busy lock — the file tree
 * shows its own seeding state while pattern files are copied.
 */
export function addRoot(path: string, slug?: string): Promise<string> {
  return call("add_root", { path, slug: slug ?? null });
}

export function importInstalledAgents(): Promise<ImportAgentsDto | typeof BLOCKED> {
  return runTask("Looking for agent folders…", () =>
    call<ImportAgentsDto>("import_installed_agents"),
  );
}

export function linkRoot(slug: string, path: string): Promise<void | typeof BLOCKED> {
  return runTask(`Linking ${slug}…`, () =>
    call<void>("link_root", { slug, path }),
  );
}

export function relocateRoot(slug: string, path: string): Promise<void | typeof BLOCKED> {
  return runTask(`Relinking ${slug}…`, () =>
    call<void>("relocate_root", { slug, path }),
  );
}

export function removeRoot(slug: string): Promise<void | typeof BLOCKED> {
  return runTask(`Unlinking ${slug}…`, () =>
    call<void>("remove_root", { slug }),
  );
}

/** Remove, then hide the project's cloud row on this Mac. */
export function forgetRoot(slug: string): Promise<void | typeof BLOCKED> {
  return runTask(`Removing ${slug}…`, () =>
    call<void>("forget_root", { slug }),
  );
}

export type WipeReport = {
  readded: string[];
  failed: { slug: string; error: string }[];
  /** False only when enabling could not publish the key wrap: no other Mac can unlock yet. */
  key_wrap_published: boolean;
};

export const WIPE_LABEL = "Wiping cloud data…";

export type WipeOptions = {
  /** Turn encryption on (or set a new password); false = a plain epoch. */
  encrypt: boolean;
  /** Required when `encrypt`. */
  password?: string | null;
  /** What a choice dialog showed; refused when the cloud has moved on. */
  seen?: WipeSeen | null;
};

export function wipeCloudData({
  encrypt,
  password,
  seen,
}: WipeOptions): Promise<WipeReport | typeof BLOCKED> {
  return runTask(WIPE_LABEL, () =>
    call<WipeReport>("wipe_cloud_data", {
      encrypt,
      password: password ?? null,
      seen: seen ?? null,
    }),
  );
}

export function encryptionStatus(): Promise<EncryptionStatus> {
  return call("encryption_status");
}

/** Rejects with the reason (e.g. a wrong password); the dialog shows it. */
export function unlock(password: string): Promise<void> {
  return call("unlock", { password });
}

/**
 * Approve another Mac's new encryption password with it. Rejects with the
 * reason (e.g. a wrong password); the dialog shows it.
 */
export function approveRekey(password: string): Promise<void> {
  return call("approve_rekey", { password });
}

/** Accept another Mac's switch to no encryption. Rejects with the reason. */
export function confirmDowngrade(): Promise<void> {
  return call("confirm_downgrade");
}

/** Forget the key now. */
export function lock(): Promise<void> {
  return call("lock");
}

/** Rejects with the reason (e.g. a wrong old password); the dialog shows it. */
export function changePassword(old: string, next: string): Promise<void> {
  return call("change_password", { old, new: next });
}

export function setLockPolicy(policy: LockPolicy): Promise<void> {
  return run(() => call("set_lock_policy", { policy }));
}

/**
 * Record the choice without a wipe; refused while encryption is on, and
 * when the cloud moved since `seen` (what the dialog showed).
 */
export function setEncryptionChoice(
  choice: EncryptionChoice,
  seen?: WipeSeen | null,
): Promise<void> {
  return run(() =>
    call("set_encryption_choice", { choice, seen: seen ?? null }),
  );
}

export function dismissEncryptionNotice(): Promise<void> {
  return run(() => call("dismiss_encryption_notice"));
}

export function onboardingState(): Promise<OnboardingState> {
  return call("onboarding_state");
}

/** Rejects with the reason; the onboarding step shows it. */
export function finishOnboarding(): Promise<void> {
  return call("finish_onboarding");
}

export function recoverRoot(slug: string): Promise<void | typeof BLOCKED> {
  return runTask(`Rebuilding ${slug}…`, () =>
    call<void>("recover_root", { slug }),
  );
}

export function listLinkable(): Promise<LinkableRow[]> {
  return call("list_linkable");
}

export function listEntries(slug: string): Promise<EntryView[]> {
  return call("list_entries", { slug });
}

export function listEntryChildren(
  slug: string,
  rel: string,
): Promise<PickerRow[]> {
  return call("list_entry_children", { slug, rel });
}

export function inspectEntry(
  slug: string,
  rel: string,
): Promise<InspectedEntryDto> {
  return call("inspect_entry", { slug, rel });
}

export function trackEntry(
  slug: string,
  rel: string,
  options: { confirmedFolderBytes?: number | null; confirmedSensitive?: boolean } = {},
): Promise<TrackResultDto> {
  return run(() =>
    call("track_entry", {
      slug,
      rel,
      confirmedFolderBytes: options.confirmedFolderBytes ?? null,
      confirmedSensitive: options.confirmedSensitive ?? false,
    }),
  );
}

export function untrackEntry(
  slug: string,
  rel: string,
): Promise<EntryView[] | typeof BLOCKED> {
  return runTask(`Untracking ${rel}…`, () =>
    call<EntryView[]>("untrack_entry", { slug, rel }),
  );
}

export type TrackBatchOp = {
  rel: string;
  action: "track" | "untrack";
  confirmedFolderBytes?: number | null;
};

/**
 * Apply staged track/untrack marks without the global busy lock.
 * The footer reads `taskLabel` while this runs.
 */
export async function applyTrackBatch(
  slug: string,
  ops: TrackBatchOp[],
): Promise<void> {
  if (ops.length === 0 || taskLabel !== null || confirmResolve !== null) return;
  setBanner(null);
  setTaskLabel("Updating tracked files…");
  const declined: string[] = [];
  const stillOver: string[] = [];
  let firstError: string | null = null;
  let cancelled = false;
  let runOps = ops;
  let confirmedOps = new Set<TrackBatchOp>();
  try {
    try {
      const sensitive = new Set<TrackBatchOp>();
      const paths: string[] = [];
      let more = false;
      for (const op of ops) {
        if (op.action !== "track") continue;
        const info = await inspectEntry(slug, op.rel);
        if (info.sensitivity === "secret") {
          sensitive.add(op);
          paths.push(op.rel);
        } else if (info.secret_descendants.length > 0) {
          sensitive.add(op);
          paths.push(...info.secret_descendants);
        }
        if (info.secret_descendants_more) more = true;
      }
      if (sensitive.size > 0) {
        const unique = [...new Set(paths)].sort();
        setTaskLabel("Confirm tracking sensitive files…");
        const answer = await waitForTrackConfirm({
          kind: "sensitive",
          rels: ops.filter((op) => sensitive.has(op)).map((op) => op.rel),
          paths: unique.slice(0, SENSITIVE_PATH_CAP),
          more: more || unique.length > SENSITIVE_PATH_CAP,
          canSkip: ops.some((op) => !sensitive.has(op)),
        });
        if (answer === "cancel") cancelled = true;
        else if (answer === "skip") {
          runOps = ops.filter((op) => !sensitive.has(op));
          declined.push(...ops.filter((op) => sensitive.has(op)).map((op) => op.rel));
        } else confirmedOps = sensitive;
      }
    } catch (err) {
      firstError = errorMessage(err, "Something went wrong");
    }
    for (let i = 0; !cancelled && firstError === null && i < runOps.length; i++) {
      const op = runOps[i]!;
      const verb = op.action === "track" ? "Tracking" : "Untracking";
      const progress = runOps.length > 1 ? ` (${i + 1} of ${runOps.length})` : "";
      setTaskLabel(`${verb} ${op.rel}…${progress}`);
      try {
        if (op.action === "untrack") {
          await call("untrack_entry", { slug, rel: op.rel });
          continue;
        }
        let confirmedFolderBytes = op.confirmedFolderBytes ?? null;
        let confirmedSensitive = confirmedOps.has(op);
        let confirmedFolder = false;
        for (;;) {
          const result = await call<TrackResultDto>("track_entry", {
            slug,
            rel: op.rel,
            confirmedFolderBytes,
            confirmedSensitive,
          });
          if (result.outcome === "done") break;
          if (result.outcome === "confirm_sensitive") {
            if (confirmedSensitive) throw new Error(`Could not track ${op.rel}`);
            setTaskLabel(`Confirm tracking ${op.rel}…${progress}`);
            const answer = await waitForTrackConfirm({
              kind: "sensitive",
              rels: [op.rel],
              paths: result.paths,
              more: result.more,
              canSkip: false,
            });
            if (answer !== "all") {
              declined.push(op.rel);
              break;
            }
            confirmedSensitive = true;
            continue;
          }
          if (confirmedFolder) {
            stillOver.push(op.rel);
            break;
          }
          setTaskLabel(`Confirm tracking ${op.rel}…${progress}`);
          const answer = await waitForTrackConfirm({
            kind: "folder_limit",
            rel: op.rel,
            bytes: result.bytes,
            folderLimit: result.folder_limit,
          });
          if (answer !== "all") {
            declined.push(op.rel);
            break;
          }
          confirmedFolderBytes = result.bytes;
          confirmedFolder = true;
        }
      } catch (err) {
        firstError = errorMessage(err, "Something went wrong");
        break;
      }
    }
    if (cancelled) {
      setBanner("Nothing was changed");
    } else if (firstError !== null) {
      reportWriteError(firstError);
    } else if (declined.length > 0 || stillOver.length > 0) {
      const parts: string[] = [];
      if (declined.length === 1) parts.push(`${declined[0]} was not tracked`);
      else if (declined.length > 1) {
        parts.push(`${declined.length} items were not tracked`);
      }
      if (stillOver.length === 1) {
        parts.push(`${stillOver[0]} is over the folder limit and was not tracked`);
      } else if (stillOver.length > 1) {
        parts.push(
          `${stillOver.length} folders are over the limit and were not tracked`,
        );
      }
      setBanner(parts.join(". "));
    }
  } finally {
    confirmResolve = null;
    trackConfirm = null;
    taskLabel = null;
    emit();
  }
}

export function defaultPatterns(): Promise<string[]> {
  return call("default_patterns");
}

export function setDefaultPatterns(patterns: string[]): Promise<void> {
  return run(() => call("set_default_patterns", { patterns }));
}

export function defaultIgnore(): Promise<string> {
  return call("default_ignore");
}

export function setDefaultIgnore(ignore: string): Promise<void> {
  return run(() => call("set_default_ignore", { ignore }));
}

/** Untrack never-list matches in every current root; files stay on disk. */
export function applyDefaultIgnore(): Promise<void | typeof BLOCKED> {
  return runTask("Applying never-list…", () => call<void>("apply_default_ignore"));
}

export function projectIgnore(slug: string): Promise<string> {
  return call("project_ignore", { slug });
}

/** Save one project's own ignore list and untrack its matches; files stay on disk. */
export function setProjectIgnore(
  slug: string,
  ignore: string,
): Promise<void | typeof BLOCKED> {
  return runTask("Applying ignore list…", () =>
    call<void>("set_project_ignore", { slug, ignore }),
  );
}

/** Track new pattern matches in every current root. */
export function applyDefaultPatterns(): Promise<void | typeof BLOCKED> {
  return runTask("Applying patterns…", () =>
    call<void>("apply_default_patterns"),
  );
}

export type PatternCatalog = {
  id: string;
  label: string;
  lines: string[];
};

export function patternCatalogs(): Promise<PatternCatalog[]> {
  return call("pattern_catalogs");
}

export function setPatternCatalog(
  catalog: string,
  patterns: string[],
): Promise<void> {
  return run(() => call("set_pattern_catalog", { catalog, patterns }));
}

export function sensitivePatterns(): Promise<string[]> {
  return call("sensitive_patterns");
}

/** The builtin sensitive patterns: always in effect, whatever the list says. */
export function builtinSensitivePatterns(): Promise<string[]> {
  return call("builtin_sensitive_patterns");
}

/** Which sensitive list matches `rel`: the fixed builtin floor, the stored list, or both. */
export type SensitiveMatch = { builtin: boolean; custom: boolean };

/**
 * `builtinOnly` answers the builtin floor alone (`custom` false) without
 * waiting for a sync cycle: for a menu that needs only `builtin`.
 */
export function sensitiveMatch(
  slug: string,
  rel: string,
  builtinOnly = false,
): Promise<SensitiveMatch> {
  return call("sensitive_match", { slug, rel, builtinOnly });
}

export function setSensitivePatterns(patterns: string[]): Promise<void> {
  return run(() => call("set_sensitive_patterns", { patterns }));
}

export function deviceName(): Promise<string> {
  return call("device_name");
}

/** Resolves to the name as stored, after the backend's own cleaning. */
export function setDeviceName(name: string): Promise<string> {
  return run(() => call("set_device_name", { name }));
}

export function listDevices(): Promise<DeviceRow[]> {
  return call("list_devices");
}

export function maxFileMb(): Promise<number> {
  return call("max_file_mb");
}

export function setMaxFileMb(mb: number): Promise<void> {
  return run(() => call("set_max_file_mb", { mb }));
}

export function maxSeedFolderMb(): Promise<number> {
  return call("max_seed_folder_mb");
}

export function setMaxSeedFolderMb(mb: number): Promise<void> {
  return run(() => call("set_max_seed_folder_mb", { mb }));
}

export function trashMaxMb(): Promise<number> {
  return call("trash_max_mb");
}

/** Rejected below 100 MB by the backend. */
export function setTrashMaxMb(mb: number): Promise<void> {
  return run(() => call("set_trash_max_mb", { mb }));
}

/** `null` or a blank name goes back to the folder name; agents are refused. */
export function setRootName(slug: string, name: string | null): Promise<void> {
  return run(() => call("set_root_name", { slug, name }));
}

export function icloudDir(): Promise<string> {
  return call("icloud_dir");
}

export function listCloudMounts(): Promise<string[]> {
  return call("list_cloud_mounts");
}

export function loginItemEnabled(): Promise<boolean> {
  return call("login_item_enabled");
}

export function setLoginItem(on: boolean): Promise<void> {
  return run(() => call("set_login_item", { on }));
}

export function listenStatus(
  handler: (payload: StatusPayload) => void,
): Promise<UnlistenFn> {
  return on<StatusPayload>("dotlore://status", handler);
}

/** `dotlore://session`: encryption on/off, lock state and the notice. */
export function listenSession(
  handler: (payload: SessionPayload) => void,
): Promise<UnlistenFn> {
  return on<SessionPayload>("dotlore://session", handler);
}

/** `dotlore://cycle`: true while a daemon cycle runs, false once it reported. */
export function listenCycle(
  handler: (running: boolean) => void,
): Promise<UnlistenFn> {
  return on<boolean>("dotlore://cycle", handler);
}

/** `dotlore://settings`: a cycle's settings sync changed something (a rename). */
export function listenSettings(handler: () => void): Promise<UnlistenFn> {
  return on<void>("dotlore://settings", handler);
}

/** `dotlore://update-progress`, from `updater.rs`. */
export type UpdateProgress =
  | { phase: "downloading"; percent: number | null }
  | { phase: "installing" }
  | { phase: "idle" };

/** The version the last update check found, or null. */
export function updateAvailable(): Promise<string | null> {
  return call("update_available");
}

/** Open the native install prompt for the update already found. */
export function promptUpdate(): Promise<void> {
  return call("prompt_update");
}

export function listenUpdate(
  handler: (version: string | null) => void,
): Promise<UnlistenFn> {
  return on<string | null>("dotlore://update", handler);
}

export function listenUpdateProgress(
  handler: (progress: UpdateProgress) => void,
): Promise<UnlistenFn> {
  return on<UpdateProgress>("dotlore://update-progress", handler);
}

/** True once when the tray's Settings row built this window. */
export function takeOpenSettings(): Promise<boolean> {
  return call("take_open_settings");
}

/** `dotlore://open-settings`, from the tray's Settings row. */
export function listenOpenSettings(handler: () => void): Promise<UnlistenFn> {
  return on("dotlore://open-settings", () => handler());
}
