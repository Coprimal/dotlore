import { pathSegments } from "./path";

/** What the Google Drive client calls the account's own root. */
const MY_DRIVE = "My Drive";

/**
 * Known File Provider mount prefixes and their brand names. A mount name
 * matches when it equals the key or starts with `key + "-"`.
 */
const SERVICES: readonly (readonly [string, string])[] = [
  ["GoogleDrive", "Google Drive"],
  ["OneDrive", "OneDrive"],
  ["Dropbox", "Dropbox"],
  ["Box", "Box"],
  ["ProtonDrive", "Proton Drive"],
];

/** The service a mount name belongs to, and what follows its key. */
function matchService(
  name: string,
): { key: string; brand: string; suffix: string } | null {
  for (const [key, brand] of SERVICES) {
    if (name === key) return { key, brand, suffix: "" };
    if (name.startsWith(`${key}-`)) {
      return { key, brand, suffix: name.slice(key.length + 1) };
    }
  }
  return null;
}

function basename(path: string): string | undefined {
  return pathSegments(path).pop();
}

/**
 * The service a Windows provider folder belongs to: `~\iCloudDrive`,
 * `~\OneDrive*`, `~\Dropbox` or Google Drive's `<drive>:\My Drive`.
 */
function windowsService(path: string): string | null {
  if (/^[A-Za-z]:\\My Drive(\\|$)/.test(path)) return "Google Drive";
  const top = /^[A-Za-z]:\\Users\\[^\\]+\\([^\\]+)/.exec(path)?.[1];
  if (top === "iCloudDrive") return "iCloud";
  if (top === "Dropbox") return "Dropbox";
  if (top === "OneDrive" || top?.startsWith("OneDrive - ")) return "OneDrive";
  return null;
}

/** Sync folders in a Linux home whose label differs from the folder name. */
const LINUX_RENAMED: Readonly<Record<string, string>> = {
  SynologyDrive: "Synology Drive",
  Sync: "Syncthing",
};

/** Sync folders in a Linux home that are labelled by their own name. */
const LINUX_PLAIN: readonly string[] = [
  "Dropbox",
  "Google Drive",
  "Nextcloud",
  "ownCloud",
  "MEGA",
  "Seafile",
  "kDrive",
  "Tresorit",
];

/** The service a `/home/<name>/<folder>` path belongs to. */
export function linuxService(path: string): string | null {
  const top = /^\/home\/[^/]+\/([^/]+)/.exec(path)?.[1];
  if (top === undefined) return null;
  if (top.startsWith("OneDrive")) return "OneDrive";
  if (LINUX_PLAIN.includes(top)) return top;
  return LINUX_RENAMED[top] ?? null;
}

/** The chooser label for a `~/Library/CloudStorage` mount name. */
export function mountLabel(name: string): string {
  if (name === MY_DRIVE) return "Google Drive";
  const service = matchService(name);
  if (service === null) return name;
  if (service.suffix === "" || service.suffix === service.key) {
    return service.brand;
  }
  return `${service.brand} — ${service.suffix}`;
}

/** The folder a mount syncs through: Google Drive's `My Drive`, else its root. */
export function mountDir(mount: string): string {
  return basename(mount)?.startsWith("GoogleDrive-")
    ? `${mount}/${MY_DRIVE}`
    : mount;
}

/** The short Settings label for a provider folder. */
export function serviceLabel(path: string): string {
  if (path.includes("/Mobile Documents/com~apple~CloudDocs")) return "iCloud";
  const google = /\/CloudStorage\/GoogleDrive-([^/]+)/.exec(path);
  if (google?.[1]) {
    const account = google[1].includes("@")
      ? google[1].slice(0, google[1].indexOf("@"))
      : google[1];
    return `GDrive ${account}`;
  }
  const mount = /\/CloudStorage\/([^/]+)/.exec(path);
  if (mount?.[1]) return matchService(mount[1])?.brand ?? mount[1];
  const home = windowsService(path) ?? linuxService(path);
  if (home !== null) return home;
  return basename(path) ?? "Other";
}
