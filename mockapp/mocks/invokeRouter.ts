import { isLinux } from "@/lib/os";
import { defaultSlug } from "@/lib/slug";
import {
  LOCKED_ERROR,
  type EncryptionStatus,
  type EntryKind,
  type EntryView,
  type FileContent,
  type InspectedEntryDto,
  type LockPolicy,
  type PickerRow,
  type RestoreResult,
  type RootRow,
  type TrashFile,
  type TrashPass,
  type TrashProject,
} from "@/lib/types";

import {
  mockSensitivity,
  toFileContent,
  toTrackedFile,
  type FileRecord,
} from "../fixtures/files";
import { LINUX_MOUNTS } from "../fixtures/roots";
import { __emit } from "./event";
import { MOCK_FILE_PATHS } from "./plugin-dialog";
import {
  clearHeld,
  fileRecord,
  gdriveMounts,
  historyKey,
  icloudPath,
  resolutionFor,
  store,
  syncConflictCount,
  trashKey,
} from "./store";

function maxFileBytes(): number {
  return store.maxFileMb * 1024 * 1024;
}

function maxSeedFolderBytes(): number {
  return store.maxSeedFolderMb * 1024 * 1024;
}

function argString(args: Record<string, unknown>, key: string): string {
  const value = args[key];
  if (typeof value !== "string" || value.length === 0) {
    throw new Error(`mockapp: ${key} is required`);
  }
  return value;
}

function emitStatus(error: string | null = null): void {
  __emit("dotlore://status", { roots: store.roots, error });
}

function emitSession(): void {
  const { enabled, unlocked, notice } = store.encryption;
  __emit("dotlore://session", { encryption_on: enabled, unlocked, notice });
}

/** Mirrors `engine::MIN_PASSWORD_CHARS`. */
const MIN_PASSWORD_CHARS = 10;
/** The Mac a wipe from this window names as the one that enabled encryption. */
const THIS_MAC = "MacBook Pro";

function encryptionView(): EncryptionStatus {
  const enc = store.encryption;
  return {
    enabled: enc.enabled,
    unlocked: enc.unlocked,
    policy: { ...enc.policy },
    outdated_devices: [...enc.outdated_devices],
    notice: enc.notice,
    choice: enc.choice,
    joining: enc.joining,
    settings_merged: enc.settings_merged,
    cloud_has_peer_data: enc.cloud_has_peer_data,
    epoch_id: enc.epoch_id,
    enabled_by: enc.enabled_by,
    key_cached: enc.key_cached,
  };
}

/** A Secret file's content is refused while the mock is encrypted and locked. */
function refuseWhileLocked(rel: string): void {
  const { enabled, unlocked } = store.encryption;
  if (enabled && !unlocked && mockSensitivity(rel, store.sensitivePatterns) === "secret") {
    throw new Error(LOCKED_ERROR);
  }
}

function requirePassword(password: unknown): string {
  if (typeof password !== "string" || [...password].length < MIN_PASSWORD_CHARS) {
    throw new Error(`the password must have at least ${MIN_PASSWORD_CHARS} characters`);
  }
  return password;
}

function lockPolicy(value: unknown): LockPolicy {
  const policy = value as Partial<LockPolicy> | null;
  if (policy?.kind === "until_quit" || policy?.kind === "on_screen_lock") {
    return { kind: policy.kind };
  }
  if (policy?.kind === "idle_minutes") {
    const minutes = (policy as { minutes?: unknown }).minutes;
    if (typeof minutes === "number" && Number.isInteger(minutes) && minutes >= 1 && minutes <= 1440) {
      return { kind: "idle_minutes", minutes };
    }
    throw new Error("idle minutes must be between 1 and 1440");
  }
  throw new Error(`mockapp: unknown lock policy ${JSON.stringify(value)}`);
}

let nextEpoch = 2;

/** Mirrors `engine::ALREADY_DECIDED`. */
const ALREADY_DECIDED =
  "already decided on another Mac: the cloud folder changed since this dialog opened";

/** Refuse a dialog's write when the cloud moved since `args.seen`. */
function checkSeen(args: Record<string, unknown>): void {
  const enc = store.encryption;
  const seen = args.seen as { epoch_id?: unknown; choice?: unknown } | null | undefined;
  if (seen && (seen.epoch_id !== enc.epoch_id || seen.choice !== enc.choice)) {
    throw new Error(ALREADY_DECIDED);
  }
}

function wipeCloudData(args: Record<string, unknown>) {
  const enc = store.encryption;
  checkSeen(args);
  if (args.encrypt === true) {
    if (args.password == null) throw new Error("encrypting needs a password");
    enc.password = requirePassword(args.password);
    enc.enabled = true;
    enc.unlocked = true;
    enc.choice = "encrypted";
    enc.enabled_by = THIS_MAC;
    enc.key_cached = true;
  } else {
    enc.enabled = false;
    enc.unlocked = false;
    enc.choice = "plain";
    enc.enabled_by = null;
    enc.key_cached = false;
  }
  enc.notice = null;
  enc.epoch_id = `epoch-${nextEpoch++}`;
  clearHeld();
  const readded = store.roots.map((row) => row.slug);
  emitSession();
  emitStatus();
  return { readded, failed: [], key_wrap_published: true };
}

/**
 * Adds each installed agent folder not tracked yet, like the engine; nothing
 * while onboarding is pending (the engine's guard: no publish before the
 * encryption choice).
 */
function importInstalledAgents() {
  if (store.onboardingPending) return { added: [], failed: [] };
  const added: string[] = [];
  for (const agent of store.installedAgents) {
    if (store.roots.some((row) => row.path === agent.path)) continue;
    const slug = defaultSlug(agent.path);
    if (store.roots.some((row) => row.slug === slug)) continue;
    store.roots.push({
      slug,
      path: agent.path,
      name: nameFromPath(agent.path),
      is_agent: true,
      linked: true,
      status: { kind: "Synced" },
    });
    store.files[slug] = structuredClone(agent.files);
    store.entries[slug] = Object.keys(agent.files)
      .sort()
      .map((key) => ({ key, kind: "file" as const, covering: [] }));
    added.push(slug);
  }
  if (added.length > 0) emitStatus();
  return { added, failed: [] };
}

function nameFromPath(path: string): string {
  const parts = path.split("/").filter((part) => part.length > 0);
  return parts.at(-1) ?? path;
}

function requireRoot(slug: string): RootRow {
  const row = store.roots.find((item) => item.slug === slug);
  if (!row) throw new Error(`Unknown root: ${slug}`);
  return row;
}

function plainRel(rel: string, allowEmpty: boolean): boolean {
  if (rel === "") return allowEmpty;
  if (rel.startsWith("/")) return false;
  return rel.split("/").every((part) => part.length > 0 && part !== "." && part !== "..");
}

function recordBytes(record: FileRecord): number {
  if (typeof record.bytes === "number") return record.bytes;
  return toFileContent(record).bytes_len;
}

function fileOverLimit(record: FileRecord): boolean {
  return record.too_large || recordBytes(record) > maxFileBytes();
}

function keysOverlap(a: string, b: string): boolean {
  const aBase = a.replace(/\/$/, "");
  const bBase = b.replace(/\/$/, "");
  const under = (entry: string, ancestor: string): boolean => {
    const trimmed = entry.replace(/\/$/, "");
    return ancestor === "" ? trimmed.length > 0 : trimmed.startsWith(`${ancestor}/`);
  };
  return (
    (a.endsWith("/") && (bBase === aBase || under(b, aBase))) ||
    (b.endsWith("/") && (aBase === bBase || under(a, bBase)))
  );
}

function withCovering(entries: EntryView[]): EntryView[] {
  return entries
    .map((entry) => ({
      ...entry,
      covering: entries
        .filter((other) => other.key !== entry.key && keysOverlap(other.key, entry.key))
        .map((other) => other.key),
    }))
    .sort((a, b) => a.key.localeCompare(b.key));
}

function isExcluded(rel: string, excludes: string[]): boolean {
  return excludes.some((key) => {
    if (key.endsWith("/")) {
      const base = key.replace(/\/$/, "");
      return rel === base || rel.startsWith(`${base}/`);
    }
    return rel === key;
  });
}

function coveredBy(rel: string, entries: EntryView[], excludes: string[] = []): boolean {
  if (entries.some((entry) => entry.key === rel || entry.key === `${rel}/`)) {
    return true;
  }
  if (isExcluded(rel, excludes)) return false;
  return entries.some((entry) => {
    if (entry.kind === "file") return entry.key === rel;
    const base = entry.key.replace(/\/$/, "");
    return rel === base || rel.startsWith(`${base}/`);
  });
}

function excludeKey(slug: string, rel: string): string {
  const files = store.files[slug] ?? {};
  if (files[rel]) return rel;
  const prefix = `${rel}/`;
  if (Object.keys(files).some((path) => path.startsWith(prefix))) {
    return prefix;
  }
  return rel;
}

function dropExclude(slug: string, key: string): void {
  const list = store.excludes[slug];
  if (!list) return;
  store.excludes[slug] = list.filter((item) => item !== key && item !== `${key}/`);
}

function coveringKey(entries: EntryView[], rel: string): string | undefined {
  return entries.find((entry) => {
    if (entry.kind !== "directory") return false;
    const base = entry.key.replace(/\/$/, "");
    return rel !== base && rel.startsWith(`${base}/`);
  })?.key;
}

function inspectPreview(slug: string, rel: string): InspectedEntryDto {
  if (!plainRel(rel, false)) throw new Error(`unsafe path ${rel}`);
  const files = store.files[slug] ?? {};
  if (files[rel]) {
    const bytes = recordBytes(files[rel]);
    const over = fileOverLimit(files[rel]);
    return {
      kind: "file",
      bytes: over ? 0 : bytes,
      folder_limit: maxSeedFolderBytes(),
      confirmation_required: false,
      skipped_too_large: over ? [{ rel, bytes }] : [],
      sensitivity: mockSensitivity(rel, store.sensitivePatterns),
      secret_descendants: [],
      secret_descendants_more: false,
    };
  }
  const prefix = `${rel}/`;
  let bytes = 0;
  const skipped: InspectedEntryDto["skipped_too_large"] = [];
  const secrets: string[] = [];
  for (const [path, record] of Object.entries(files)) {
    if (path !== rel && !path.startsWith(prefix)) continue;
    if (mockSensitivity(path, store.sensitivePatterns) === "secret") secrets.push(path);
    const size = recordBytes(record);
    if (fileOverLimit(record)) skipped.push({ rel: path, bytes: size });
    else bytes += size;
  }
  return {
    kind: "directory",
    bytes,
    folder_limit: maxSeedFolderBytes(),
    confirmation_required: bytes > maxSeedFolderBytes(),
    skipped_too_large: skipped,
    sensitivity: null,
    secret_descendants: secrets.sort().slice(0, 20),
    secret_descendants_more: secrets.length > 20,
  };
}

function listChildren(slug: string, rel: string): PickerRow[] {
  if (!plainRel(rel, true)) throw new Error(`unsafe path ${rel}`);
  const names = new Map<string, string>();
  const prefix = rel ? `${rel}/` : "";
  const consider = (path: string, asDir: boolean): void => {
    if (rel === "") {
      const [first, ...rest] = path.split("/");
      if (!first) return;
      names.set(first, rest.length || asDir ? "directory" : "file");
      return;
    }
    if (!path.startsWith(prefix)) return;
    const rest = path.slice(prefix.length);
    if (!rest) return;
    const [first, ...more] = rest.split("/");
    if (!first) return;
    names.set(first, more.length || asDir ? "directory" : "file");
  };
  for (const path of Object.keys(store.files[slug] ?? {})) {
    consider(path, false);
  }
  for (const entry of store.entries[slug] ?? []) {
    consider(entry.key.replace(/\/$/, ""), entry.kind === "directory");
  }
  for (const extra of store.pickerExtra[slug]?.[rel] ?? []) {
    if (extra.kind === "symlink") continue;
    names.set(extra.name, extra.kind);
  }
  return [...names.entries()]
    .map(([name, kind]) => ({
      name,
      kind,
      rel: rel ? `${rel}/${name}` : name,
      sensitivity:
        kind === "file"
          ? mockSensitivity(rel ? `${rel}/${name}` : name, store.sensitivePatterns)
          : null,
      included: (store.entries[slug] ?? []).some((entry) =>
        patternMatchesRel(entry.key, rel ? `${rel}/${name}` : name),
      ),
    }))
    .sort((a, b) => a.name.localeCompare(b.name));
}

function patternMatchesRel(pattern: string, rel: string): boolean {
  if (pattern.endsWith("/")) {
    const base = pattern.replace(/\/$/, "");
    return rel === base || rel.startsWith(`${base}/`);
  }
  return rel === pattern;
}

function emptyFileRecord(): FileRecord {
  return { text: "", binary: false, too_large: false, bytes: 0, state: "Synced" };
}

/** Dropdown order. `projects` lines come from `store.defaultPatterns`; other ids use a short builtin. */
const PATTERN_CATALOGS: readonly {
  id: string;
  label: string;
  builtin: readonly string[];
}[] = [
  { id: "projects", label: "Projects", builtin: [] },
  { id: "claude", label: "Claude", builtin: ["CLAUDE.md"] },
  { id: "codex", label: "Codex", builtin: ["AGENTS.md"] },
  { id: "cursor", label: "Cursor", builtin: [".cursor/"] },
  { id: "gemini", label: "Gemini", builtin: ["GEMINI.md"] },
  { id: "opencode", label: "OpenCode", builtin: ["opencode.json"] },
  { id: "continue", label: "Continue", builtin: ["config.yaml"] },
  { id: "junie", label: "Junie", builtin: ["guidelines.md"] },
  { id: "kiro", label: "Kiro", builtin: ["steering/"] },
  { id: "roo", label: "Roo", builtin: ["rules/"] },
  { id: "cline", label: "Cline", builtin: ["skills/"] },
  { id: "windsurf", label: "Windsurf", builtin: [".windsurfrules"] },
  { id: "other", label: "Other agents", builtin: ["AGENTS.md", "skills/"] },
];

function stringPatterns(value: unknown): string[] {
  if (!Array.isArray(value)) {
    throw new Error("mockapp: patterns is required");
  }
  return value.filter((item): item is string => typeof item === "string");
}

function catalogLines(id: string, builtin: readonly string[]): string[] {
  if (id === "projects") return store.defaultPatterns;
  if (Object.hasOwn(store.agentPatterns, id)) return store.agentPatterns[id] ?? [];
  return [...builtin];
}

/** Seed include-list entries from `defaultPatterns` — match fixture files or create empty keys. */
function seedEntriesFromDefaults(slug: string): EntryView[] {
  const files = store.files[slug] ?? (store.files[slug] = {});
  const seeded: EntryView[] = [];
  for (const pattern of store.defaultPatterns) {
    const isDir = pattern.endsWith("/");
    const matches = Object.keys(files).filter((rel) => patternMatchesRel(pattern, rel));
    if (matches.length === 0 && !isDir) {
      files[pattern] = files[pattern] ?? emptyFileRecord();
    }
    seeded.push({
      key: pattern,
      kind: isDir ? "directory" : "file",
      covering: [],
    });
  }
  return withCovering(seeded);
}

function confirmedFolderBytes(args: Record<string, unknown>): number | null {
  if (typeof args.confirmedFolderBytes === "number") {
    return args.confirmedFolderBytes;
  }
  if (typeof args.confirmed_folder_bytes === "number") {
    return args.confirmed_folder_bytes;
  }
  return null;
}

type TrashArgs = { slug: string; day: string; pass: string; rel: string | null };

function trashArgs(args: Record<string, unknown>): TrashArgs {
  return {
    slug: argString(args, "slug"),
    day: argString(args, "day"),
    pass: argString(args, "pass"),
    rel: args.rel == null ? null : argString(args, "rel"),
  };
}

function requireTrashPass({ slug, day, pass }: TrashArgs): {
  project: TrashProject;
  entry: TrashPass;
} {
  const project = store.trash.find((item) => item.slug === slug);
  const entry = project?.passes.find((item) => item.day === day && item.pass === pass);
  if (!project || !entry) throw new Error(`No such trash pass: ${slug}/${day}/${pass}`);
  return { project, entry };
}

/** `rel` is a file, a folder prefix, or null for the whole pass. */
function inTrashTarget(file: TrashFile, rel: string | null): boolean {
  return rel === null || file.rel === rel || file.rel.startsWith(`${rel}/`);
}

/** `docs/a.md` -> `docs/a.restored.md`; a name with no extension (or a dotfile) gets the suffix on the whole name. */
function restoredRel(rel: string): string {
  const slash = rel.lastIndexOf("/");
  const dir = rel.slice(0, slash + 1);
  const name = rel.slice(slash + 1);
  const dot = name.lastIndexOf(".");
  if (dot <= 0) return `${dir}${name}.restored`;
  return `${dir}${name.slice(0, dot)}.restored${name.slice(dot)}`;
}

function restoreTrash(args: Record<string, unknown>): RestoreResult {
  const target = trashArgs(args);
  const choice = args.choice;
  if (choice !== "ask" && choice !== "replace" && choice !== "keep_both") {
    throw new Error(`mockapp: unknown restore choice ${String(choice)}`);
  }
  const { project, entry } = requireTrashPass(target);
  if (project.root === null) {
    throw new Error(
      `${project.slug} was removed from Dotlore; its trash can no longer be restored`,
    );
  }
  const files = entry.files.filter((file) => inTrashTarget(file, target.rel));
  if (files.length === 0) throw new Error("nothing to restore in this trash item");
  if (choice === "ask") {
    const rels = files.filter((file) => file.status === "differs").map((file) => file.rel);
    if (rels.length > 0) return { kind: "existing", rels };
  }
  const restored: { from: string; to: string }[] = [];
  const unchanged: string[] = [];
  const tracked: string[] = [];
  for (const file of files) {
    if (file.status === "same") {
      unchanged.push(file.rel);
    } else if (file.status === "differs" && choice === "keep_both") {
      // The live file is left alone, so it still differs from this copy.
      const to = restoredRel(file.rel);
      restored.push({ from: file.rel, to });
      const content = store.trashContents[trashKey(target.slug, target.day, target.pass, file.rel)];
      const files = store.files[target.slug] ?? (store.files[target.slug] = {});
      files[to] = {
        text: content?.text ?? null,
        binary: content?.binary ?? false,
        too_large: content?.too_large ?? false,
        bytes: file.bytes,
      };
      const entries = store.entries[target.slug] ?? (store.entries[target.slug] = []);
      if (!coveredBy(to, entries, store.excludes[target.slug] ?? [])) {
        entries.push({ key: to, kind: "file", covering: [] });
        store.entries[target.slug] = withCovering(entries);
        tracked.push(to);
      }
    } else {
      restored.push({ from: file.rel, to: file.rel });
      file.status = "same";
    }
  }
  emitStatus();
  return { kind: "done", restored, unchanged, skipped: [], tracked, kept_local: [], track_error: null };
}

function deleteTrash(args: Record<string, unknown>): void {
  const target = trashArgs(args);
  const { project, entry } = requireTrashPass(target);
  const doomed = entry.files.filter((file) => inTrashTarget(file, target.rel));
  if (doomed.length === 0) {
    throw new Error(`No such trash item: ${target.rel ?? target.pass}`);
  }
  for (const file of doomed) {
    delete store.trashContents[trashKey(target.slug, target.day, target.pass, file.rel)];
  }
  entry.files = entry.files.filter((file) => !inTrashTarget(file, target.rel));
  project.passes = project.passes.filter((item) => item.files.length > 0);
  store.trash = store.trash.filter((item) => item.passes.length > 0);
}

function deleteTrashOlderThan(args: Record<string, unknown>): number {
  const before = argString(args, "before");
  if (!/^\d{4}-\d{2}-\d{2}$/.test(before)) {
    throw new Error(`invalid trash day ${JSON.stringify(before)}`);
  }
  let removed = 0;
  for (const project of store.trash) {
    project.passes = project.passes.filter((entry) => {
      if (entry.day === "undated" || entry.day >= before) return true;
      for (const file of entry.files) {
        delete store.trashContents[trashKey(project.slug, entry.day, entry.pass, file.rel)];
      }
      removed += 1;
      return false;
    });
  }
  store.trash = store.trash.filter((item) => item.passes.length > 0);
  return removed;
}

type HistoryArgs = { slug: string; rel: string; commit: string };

function historyArgs(args: Record<string, unknown>): HistoryArgs {
  return {
    slug: argString(args, "slug"),
    rel: argString(args, "rel"),
    commit: argString(args, "commit"),
  };
}

/** The content of `rel` at `commit`; a version that deleted the file has none. */
function requireHistoryContent({ slug, rel, commit }: HistoryArgs): FileContent {
  const version = store.history[slug]?.[rel]?.find((item) => item.commit === commit);
  if (!version) throw new Error(`${commit} is not a version of ${rel}`);
  const content = store.historyContents[historyKey(slug, rel, commit)];
  if (version.deleted || !content) throw new Error(`${rel} does not exist at ${commit}`);
  return content;
}

function sameContent(record: FileRecord, content: FileContent): boolean {
  const live = toFileContent(record);
  return (
    live.text === content.text &&
    live.binary === content.binary &&
    live.bytes_len === content.bytes_len
  );
}

function restoreHistory(args: Record<string, unknown>): RestoreResult {
  const target = historyArgs(args);
  const choice = args.choice;
  if (choice !== "ask" && choice !== "replace" && choice !== "keep_both") {
    throw new Error(`mockapp: unknown restore choice ${String(choice)}`);
  }
  const row = store.roots.find((item) => item.slug === target.slug);
  if (!row) {
    throw new Error(
      `${target.slug} was removed from Dotlore; its history can no longer be restored`,
    );
  }
  if (row.status.kind === "RootMissing") {
    throw new Error(`the project folder ${row.path} is missing`);
  }
  const content = requireHistoryContent(target);
  const files = store.files[target.slug] ?? (store.files[target.slug] = {});
  const live = files[target.rel];
  const done = (
    restored: { from: string; to: string }[],
    unchanged: string[],
    tracked: string[],
  ): RestoreResult => ({
    kind: "done",
    restored,
    unchanged,
    skipped: [],
    tracked,
    kept_local: [],
    track_error: null,
  });
  if (live && sameContent(live, content)) return done([], [target.rel], []);
  if (live && choice === "ask") return { kind: "existing", rels: [target.rel] };
  // Keep both leaves the live file alone and writes a sibling.
  const to = live && choice === "keep_both" ? restoredRel(target.rel) : target.rel;
  files[to] = {
    text: content.text,
    binary: content.binary,
    too_large: content.too_large,
    bytes: content.bytes_len,
  };
  if (to === target.rel) {
    store.deletedFiles[target.slug] = (store.deletedFiles[target.slug] ?? []).filter(
      (item) => item.rel !== target.rel,
    );
  }
  const tracked: string[] = [];
  const entries = store.entries[target.slug] ?? (store.entries[target.slug] = []);
  if (!coveredBy(to, entries, store.excludes[target.slug] ?? [])) {
    entries.push({ key: to, kind: "file", covering: [] });
    store.entries[target.slug] = withCovering(entries);
    tracked.push(to);
  }
  emitStatus();
  return done([{ from: target.rel, to }], [], tracked);
}

const handlers: Record<
  string,
  (args: Record<string, unknown>) => unknown
> = {
  list_roots: () => store.roots,
  tracked_files: (args) => {
    const slug = argString(args, "slug");
    const entries = store.entries[slug] ?? [];
    return Object.entries(store.files[slug] ?? {})
      .filter(([rel]) => coveredBy(rel, entries, store.excludes[slug] ?? []))
      .map(([rel, record]) => toTrackedFile(rel, record, store.sensitivePatterns));
  },
  read_file: (args) => {
    const slug = argString(args, "slug");
    const rel = argString(args, "rel");
    const record = fileRecord(slug, rel);
    if (!record) throw new Error(`No such file: ${slug}/${rel}`);
    refuseWhileLocked(rel);
    return toFileContent(record);
  },
  conflicts: (args) => store.conflicts[argString(args, "slug")] ?? [],
  open_resolution: (args) => {
    const rel = argString(args, "rel");
    refuseWhileLocked(rel);
    return {
      ...resolutionFor(argString(args, "slug"), rel),
      secret: mockSensitivity(rel, store.sensitivePatterns) === "secret",
    };
  },
  close_resolution: () => undefined,
  resolve_conflict: (args) => {
    const slug = argString(args, "slug");
    const rel = argString(args, "rel");
    const content = typeof args.content === "string" ? args.content : "";
    const files = store.files[slug] ?? (store.files[slug] = {});
    files[rel] = { text: content, binary: false, too_large: false };
    store.conflicts[slug] = (store.conflicts[slug] ?? []).filter(
      (view) => view.live !== rel,
    );
    syncConflictCount(slug);
    emitStatus();
    return { outcome: "applied" };
  },
  resolve_binary: (args) => {
    const slug = argString(args, "slug");
    const rel = argString(args, "rel");
    if (args.keep === "other") {
      const { binary, siblings } = resolutionFor(slug, rel);
      const path = typeof args.sibling === "string" ? args.sibling : null;
      const kept = path ? siblings.find((item) => item.path === path) : siblings[0];
      if (!kept || (!path && siblings.length > 1)) {
        throw new Error(`mockapp: no single sibling to keep for ${rel}`);
      }
      if (!binary && kept.text !== null) {
        const files = store.files[slug] ?? (store.files[slug] = {});
        files[rel] = { text: kept.text, binary: false, too_large: false };
      }
    }
    store.conflicts[slug] = (store.conflicts[slug] ?? []).filter(
      (view) => view.live !== rel,
    );
    syncConflictCount(slug);
    emitStatus();
    return { outcome: "applied" };
  },
  provider_dir: () => store.providerDir,
  cloud_upload: () => ({ kind: "Unknown" }),
  git_missing: () => store.gitMissing,
  sync_now: () => {
    emitStatus();
  },
  set_provider: (args) => {
    store.providerDir = argString(args, "dir");
  },
  add_root: (args) => {
    const path = argString(args, "path");
    if (MOCK_FILE_PATHS.has(path)) {
      throw new Error(`${path} is not a directory`);
    }
    const slug =
      typeof args.slug === "string" && args.slug.length > 0
        ? args.slug
        : defaultSlug(path);
    if (store.roots.some((row) => row.slug === slug)) {
      throw new Error(`Slug already tracked: ${slug}`);
    }
    store.roots.push({
      slug,
      path,
      name: nameFromPath(path),
      is_agent: false,
      linked: true,
      status: { kind: "Synced" },
    });
    store.files[slug] = store.files[slug] ?? {};
    store.entries[slug] = seedEntriesFromDefaults(slug);
    emitStatus();
    return slug;
  },
  import_installed_agents: importInstalledAgents,
  link_root: (args) => {
    const slug = argString(args, "slug");
    const path = argString(args, "path");
    if (store.roots.some((row) => row.slug === slug)) {
      throw new Error(`Slug already tracked: ${slug}`);
    }
    store.roots.push({
      slug,
      path,
      name: nameFromPath(path),
      is_agent: false,
      linked: true,
      status: { kind: "Synced" },
    });
    store.files[slug] = store.files[slug] ?? {
      "CLAUDE.md": {
        text: `# ${slug}\n`,
        binary: false,
        too_large: false,
      },
    };
    store.entries[slug] = store.entries[slug] ?? [
      { key: "CLAUDE.md", kind: "file", covering: [] },
    ];
    store.linkable = store.linkable.filter((item) => item.slug !== slug);
    emitStatus();
  },
  remove_root: (args) => {
    const slug = argString(args, "slug");
    store.roots = store.roots.filter((row) => row.slug !== slug);
    delete store.files[slug];
    delete store.conflicts[slug];
    delete store.entries[slug];
    delete store.pickerExtra[slug];
    emitStatus();
  },
  wipe_cloud_data: wipeCloudData,
  encryption_status: () => encryptionView(),
  unlock: (args) => {
    const password = requirePassword(args.password);
    const enc = store.encryption;
    if (!enc.enabled) throw new Error("encryption is off");
    if (password !== enc.password) throw new Error("wrong password");
    enc.unlocked = true;
    // An unlock writes this Mac's key wrap for the joined epoch.
    enc.key_cached = true;
    clearHeld();
    emitSession();
    emitStatus();
  },
  lock: () => {
    if (!store.encryption.enabled) return;
    store.encryption.unlocked = false;
    emitSession();
  },
  change_password: (args) => {
    const enc = store.encryption;
    if (!enc.enabled) throw new Error("encryption is off");
    if (args.old !== enc.password) throw new Error("wrong password");
    enc.password = requirePassword(args.new);
  },
  set_lock_policy: (args) => {
    store.encryption.policy = lockPolicy(args.policy);
  },
  set_encryption_choice: (args) => {
    const choice = args.choice;
    if (choice !== "plain" && choice !== "encrypted") {
      throw new Error(`mockapp: unknown encryption choice ${String(choice)}`);
    }
    checkSeen(args);
    if (store.encryption.enabled) {
      throw new Error("encryption is on; wipe the cloud copy to turn it off");
    }
    store.encryption.choice = choice;
    emitStatus();
  },
  dismiss_encryption_notice: () => {
    store.encryption.notice = null;
    emitSession();
  },
  onboarding_state: () => ({ pending: store.onboardingPending }),
  finish_onboarding: () => {
    store.onboardingPending = false;
  },
  take_open_unlock: () => false,
  recover_root: (args) => {
    const row = requireRoot(argString(args, "slug"));
    row.status = { kind: "Synced" };
    if (row.path.includes("/gone/")) {
      row.path = `/Users/demo/Recovered/${row.slug}`;
    }
    emitStatus();
  },
  list_linkable: () =>
    store.linkable.filter(
      (row) => !store.roots.some((item) => item.slug === row.slug),
    ),
  list_entries: (args) =>
    withCovering(store.entries[argString(args, "slug")] ?? []),
  list_entry_children: (args) =>
    listChildren(argString(args, "slug"), String(args.rel ?? "")),
  inspect_entry: (args) =>
    inspectPreview(argString(args, "slug"), argString(args, "rel")),
  track_entry: (args) => {
    const slug = argString(args, "slug");
    const rel = argString(args, "rel");
    const preview = inspectPreview(slug, rel);
    const secrets =
      preview.kind === "file"
        ? preview.sensitivity === "secret"
          ? [rel]
          : []
        : preview.secret_descendants;
    if (
      secrets.length > 0 &&
      args.confirmedSensitive !== true &&
      args.confirmed_sensitive !== true
    ) {
      return {
        outcome: "confirm_sensitive",
        paths: secrets,
        more: preview.secret_descendants_more,
      };
    }
    if (preview.kind === "file") {
      const skipped = preview.skipped_too_large[0];
      if (skipped) {
        throw new Error(
          `${rel} is ${skipped.bytes} bytes (limit ${maxFileBytes()} bytes)`,
        );
      }
    } else if (preview.confirmation_required) {
      const approved = confirmedFolderBytes(args) ?? 0;
      if (approved < preview.bytes) {
        return {
          outcome: "needs_confirmation",
          bytes: preview.bytes,
          folder_limit: preview.folder_limit,
          confirmation_required: true,
          skipped_too_large: preview.skipped_too_large,
        };
      }
    }
    const kind: EntryKind = preview.kind;
    const key = kind === "directory" ? (rel.endsWith("/") ? rel : `${rel}/`) : rel;
    const list = store.entries[slug] ?? (store.entries[slug] = []);
    if (!list.some((entry) => entry.key === key)) {
      list.push({ key, kind, covering: [] });
    }
    dropExclude(slug, key);
    store.entries[slug] = withCovering(list);
    return { outcome: "done" };
  },
  untrack_entry: (args) => {
    const slug = argString(args, "slug");
    const rel = argString(args, "rel");
    if (!plainRel(rel, false)) throw new Error(`unsafe path ${rel}`);
    const list = store.entries[slug] ?? [];
    const exact = list.find((entry) => entry.key === rel || entry.key === `${rel}/`);
    const cover = coveringKey(list, rel);
    if (exact && !cover) {
      store.entries[slug] = withCovering(list.filter((entry) => entry.key !== exact.key));
      return store.entries[slug];
    }
    if (cover || exact) {
      if (exact) {
        store.entries[slug] = withCovering(list.filter((entry) => entry.key !== exact.key));
      }
      const key = excludeKey(slug, rel);
      const excluded = store.excludes[slug] ?? (store.excludes[slug] = []);
      if (!excluded.includes(key)) excluded.push(key);
      return store.entries[slug] ?? [];
    }
    throw new Error(`cannot untrack ${rel}: not an explicit include entry`);
  },
  icloud_dir: () => (isLinux ? "" : icloudPath()),
  list_cloud_mounts: () => (isLinux ? [...LINUX_MOUNTS] : gdriveMounts()),
  login_item_enabled: () => store.loginItem,
  update_available: () => null,
  prompt_update: () => undefined,
  set_login_item: (args) => {
    store.loginItem = Boolean(args.on);
  },
  default_patterns: () => store.defaultPatterns,
  set_default_patterns: (args) => {
    store.defaultPatterns = stringPatterns(args.patterns);
  },
  sensitive_patterns: () => store.sensitivePatterns,
  set_sensitive_patterns: (args) => {
    store.sensitivePatterns = stringPatterns(args.patterns);
  },
  pattern_catalogs: () =>
    PATTERN_CATALOGS.map(({ id, label, builtin }) => ({
      id,
      label,
      lines: catalogLines(id, builtin),
    })),
  set_pattern_catalog: (args) => {
    const catalog = argString(args, "catalog");
    const patterns = stringPatterns(args.patterns);
    if (catalog === "projects") {
      store.defaultPatterns = patterns;
      return;
    }
    if (!PATTERN_CATALOGS.some((row) => row.id === catalog)) {
      throw new Error(`unknown pattern catalog ${catalog}`);
    }
    store.agentPatterns[catalog] = patterns;
  },
  default_ignore: () => store.defaultIgnore,
  set_default_ignore: (args) => {
    store.defaultIgnore = typeof args.ignore === "string" ? args.ignore : "";
  },
  max_file_mb: () => store.maxFileMb,
  set_max_file_mb: (args) => {
    if (typeof args.mb !== "number" || !Number.isFinite(args.mb)) {
      throw new Error("mockapp: mb is required");
    }
    store.maxFileMb = args.mb;
  },
  open_app_home: () => undefined,
  open_trash: () => undefined,
  list_trash: () => structuredClone(store.trash),
  read_trash_file: (args) => {
    const target = trashArgs(args);
    const rel = argString(args, "rel");
    const { entry } = requireTrashPass(target);
    const file = entry.files.find((item) => item.rel === rel);
    if (!file) throw new Error(`No such trash file: ${target.slug}/${rel}`);
    refuseWhileLocked(rel);
    const stored = store.trashContents[trashKey(target.slug, target.day, target.pass, rel)];
    if (stored) return { ...stored };
    const text = `Trash copy of ${rel}\n`;
    return { text, binary: false, too_large: false, bytes_len: text.length };
  },
  restore_trash: restoreTrash,
  file_history: (args) => {
    const slug = argString(args, "slug");
    const rel = argString(args, "rel");
    requireRoot(slug);
    return structuredClone(store.history[slug]?.[rel] ?? []);
  },
  deleted_files: (args) => {
    const slug = argString(args, "slug");
    requireRoot(slug);
    return structuredClone(store.deletedFiles[slug] ?? []);
  },
  read_history_file: (args) => {
    const target = historyArgs(args);
    const content = requireHistoryContent(target);
    refuseWhileLocked(target.rel);
    return { ...content };
  },
  restore_history: restoreHistory,
  delete_trash: deleteTrash,
  delete_trash_older_than: deleteTrashOlderThan,
  empty_trash: () => {
    store.trash = [];
    store.trashContents = {};
  },
  max_seed_folder_mb: () => store.maxSeedFolderMb,
  set_max_seed_folder_mb: (args) => {
    if (typeof args.mb !== "number" || !Number.isFinite(args.mb)) {
      throw new Error("mockapp: mb is required");
    }
    store.maxSeedFolderMb = args.mb;
  },
  trash_max_mb: () => store.trashMaxMb,
  set_trash_max_mb: (args) => {
    if (typeof args.mb !== "number" || !Number.isFinite(args.mb)) {
      throw new Error("mockapp: mb is required");
    }
    if (!Number.isInteger(args.mb) || args.mb < 100) {
      throw new Error("the trash size limit must be at least 100 MB");
    }
    store.trashMaxMb = args.mb;
  },
};

export async function route(
  cmd: string,
  args: Record<string, unknown>,
): Promise<unknown> {
  const handler = handlers[cmd];
  if (!handler) {
    console.info(`[mockapp] invoke '${cmd}'`, args, "→ unhandled");
    throw new Error(`mockapp: no handler for ${cmd}`);
  }
  return handler(args);
}
