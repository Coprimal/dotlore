import { computer, isLinux } from "./os";
import type {
  ConflictView,
  EncryptionStatus,
  EntryView,
  FileContent,
  RootRow,
  TrackedFile,
  UploadState,
} from "./types";

// Demo mode for the guided tour: while it is on, `tauri-gate.ts` (behind
// `ipc.ts` and `types.ts`) answers the tour's reads from the table below and
// refuses every other command, so the tour never reaches the backend. Imports
// no ipc and no gate (they import this module).

let demoMode = false;
const endListeners = new Set<() => void>();

export function setDemoMode(on: boolean): void {
  const ended = demoMode && !on;
  demoMode = on;
  if (ended) for (const listener of [...endListeners]) listener();
}

/** Called each time demo mode turns off (the tour ended); returns the unsubscribe. */
export function onDemoModeEnd(listener: () => void): () => void {
  endListeners.add(listener);
  return () => {
    endListeners.delete(listener);
  };
}

export function isDemoMode(): boolean {
  return demoMode;
}

/** The message of every demo refusal. */
export const DEMO_REFUSAL = "not available during the tour";

/** A command refused because demo mode is on; it never reached the backend. */
export class DemoModeError extends Error {
  readonly command: string;

  constructor(command: string) {
    super(DEMO_REFUSAL);
    this.name = "DemoModeError";
    this.command = command;
  }
}

/** A demo refusal, bare or after a caller's label prefix: expected, never reported. */
export function isDemoRefusal(message: string): boolean {
  return message.endsWith(DEMO_REFUSAL);
}

/** The demo project. A made-up path, never one of the user's. */
export const DEMO_ROOT: RootRow = {
  slug: "demo-app",
  path: "~/Projects/demo-app",
  name: "demo-app",
  is_agent: false,
  linked: true,
  status: { kind: "Conflicts", detail: 1 },
  rev: null,
  held: 1,
};

export const DEMO_ROOTS: RootRow[] = [DEMO_ROOT];

/** The made-up other device. */
const DEMO_PEER = isLinux ? "Studio PC" : "Studio Mac";

const DEMO_TEXTS: Record<string, string> = {
  "CLAUDE.md":
    "# demo-app\n\nNotes for the coding agent.\n\n- Use pnpm for every script\n- Keep commits small\n",
  ".claude/settings.json": '{\n  "permissions": {\n    "allow": ["Bash(pnpm test)"]\n  }\n}\n',
  ".env.local": "API_KEY=demo-only-not-a-real-key\n",
  "docs/notes.md": "# Notes\n\nA change waiting for the next sync.\n",
  "CLAUDE.conflict-1a2b3c4d-9f8e7d6.md":
    `# demo-app\n\nNotes for the coding agent, as the other ${computer()} wrote them.\n`,
};

const TOO_LARGE_BYTES = 80 * 1024 * 1024;

function bytesOf(rel: string): number {
  return new TextEncoder().encode(DEMO_TEXTS[rel] ?? "").length;
}

/** Every `FileSync` state and both sensitivity marks. */
export const DEMO_FILES: TrackedFile[] = [
  { rel: "CLAUDE.md", bytes: bytesOf("CLAUDE.md"), state: "Synced", sensitivity: null },
  {
    rel: ".claude/settings.json",
    bytes: bytesOf(".claude/settings.json"),
    state: "Synced",
    sensitivity: "tokenHint",
  },
  { rel: ".env.local", bytes: bytesOf(".env.local"), state: "Held", sensitivity: "secret" },
  { rel: "docs/notes.md", bytes: bytesOf("docs/notes.md"), state: "Pending", sensitivity: null },
  { rel: "docs/demo-video.mov", bytes: TOO_LARGE_BYTES, state: "TooLarge", sensitivity: null },
];

export const DEMO_ENTRIES: EntryView[] = [
  { key: "CLAUDE.md", kind: "file", covering: [] },
  { key: ".claude/", kind: "directory", covering: [] },
  { key: ".env.local", kind: "file", covering: [] },
  { key: "docs/", kind: "directory", covering: [] },
];

/** One conflict on `CLAUDE.md`, with its sibling from another device. */
export const DEMO_CONFLICTS: ConflictView[] = [
  {
    live: "CLAUDE.md",
    sibling: "CLAUDE.conflict-1a2b3c4d-9f8e7d6.md",
    loserId8: "1a2b3c4d",
    loserName: DEMO_PEER,
    loserIsMe: false,
  },
];

/**
 * Encryption on and locked: Secret files carry the "Encrypted" badge and the
 * Held one waits for an unlock.
 */
export const DEMO_ENCRYPTION: EncryptionStatus = {
  enabled: true,
  unlocked: false,
  policy: { kind: "until_quit" },
  outdated_devices: [],
  notice: null,
  choice: "encrypted",
  joining: false,
  settings_merged: true,
  cloud_has_peer_data: true,
  epoch_id: "demo-epoch",
  enabled_by: DEMO_PEER,
  key_cached: false,
};

const DEMO_UPLOAD: UploadState = { kind: "Uploaded" };

const DEMO_MAX_FILE_MB = 50;

function demoFile(rel: string): FileContent {
  if (rel === "docs/demo-video.mov") {
    return { text: null, binary: true, too_large: true, bytes_len: TOO_LARGE_BYTES };
  }
  const text = DEMO_TEXTS[rel] ?? "";
  return { text, binary: false, too_large: false, bytes_len: bytesOf(rel) };
}

type Args = Record<string, unknown> | undefined;

const forDemo = <T>(args: Args, value: T, empty: T): T =>
  args?.slug === DEMO_ROOT.slug ? value : empty;

/**
 * The tour's reads, keyed by backend command name. Never add
 * `onboarding_state`: `EncryptionUpgradePrompt` relies on it being refused,
 * so it cannot open its must-answer dialog on demo data.
 */
const DEMO_READS: Record<string, (args: Args) => unknown> = {
  list_roots: () => DEMO_ROOTS,
  tracked_files: (args) => forDemo(args, DEMO_FILES, []),
  list_entries: (args) => forDemo(args, DEMO_ENTRIES, []),
  conflicts: (args) => forDemo(args, DEMO_CONFLICTS, []),
  max_file_mb: () => DEMO_MAX_FILE_MB,
  // The sidebar's Trash count: an empty trash, never the user's.
  list_trash: () => [],
  read_file: (args) => demoFile(String(args?.rel ?? "")),
  encryption_status: () => DEMO_ENCRYPTION,
  cloud_upload: () => DEMO_UPLOAD,
  update_available: () => null,
  take_open_settings: () => false,
  // The real one-shot flag is not consumed.
  take_open_unlock: () => false,
  take_open_view: () => null,
};

/** Answer `cmd` from the demo table, or reject with [`DemoModeError`]. */
export function demoCall<T>(cmd: string, args?: Args): Promise<T> {
  const read = Object.hasOwn(DEMO_READS, cmd) ? DEMO_READS[cmd] : undefined;
  if (!read) return Promise.reject(new DemoModeError(cmd));
  return Promise.resolve(read(args) as T);
}
