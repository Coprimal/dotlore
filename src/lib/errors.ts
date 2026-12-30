import { platform } from "@/lib/os";

export function errorMessage(error: unknown, fallback: string): string {
  if (typeof error === "string" && error.length > 0) return error;
  if (error instanceof Error && error.message.length > 0) return error.message;
  return fallback;
}

/**
 * First run has no sync runtime until a cloud folder is chosen.
 * Onboarding already asks for that folder, so this is not an error to show.
 */
const NO_RUNTIME_YET = "no sync runtime is running — pick a provider folder first";

/** The global cycle error, minus the first-run "no runtime yet" refusal. */
export function visibleSyncError(
  providerDir: string | null,
  error: string | null,
): string | null {
  if (providerDir === null && error === NO_RUNTIME_YET) return null;
  return error;
}

export type FriendlyError = { title: string; detail: string };

/**
 * Plain copy for the engine's common failures. The engine chains causes with
 * `{e:#}`, so the specific matches (git, cloud folder) come before the OS
 * errors they wrap.
 */
const KNOWN: Array<[RegExp, string]> = [
  [
    /failed to spawn git.*no such file or directory|git not found/i,
    {
      mac: "git not found. Install the Xcode Command Line Tools (xcode-select --install).",
      windows: "git not found. Install Git for Windows from git-scm.com.",
      linux: "git not found. Install git with your package manager.",
    }[platform],
  ],
  [
    /provider folder .* is missing|no provider folder is configured|no cloud folder set|pick a provider folder first/i,
    "Cloud folder not found. Check that it exists, or choose it again in Settings.",
  ],
  [/os error 28|no space left on device|disk full/i, "Disk full. Free some space, then retry."],
  [/permission denied/i, "Permission denied. Dotlore can't read or write this location."],
  [/no such file or directory/i, "File or folder not found."],
];

const TITLE_MAX = 120;

/** A short title for `raw`; `detail` always keeps the raw text. */
export function friendlyError(raw: string): FriendlyError {
  for (const [pattern, title] of KNOWN) {
    if (pattern.test(raw)) return { title, detail: raw };
  }
  const first = raw.trim().split("\n", 1)[0]?.trim() ?? "";
  if (first.length === 0) return { title: "Something went wrong.", detail: raw };
  const title = first.length > TITLE_MAX ? `${first.slice(0, TITLE_MAX - 1)}…` : first;
  return { title, detail: raw };
}
