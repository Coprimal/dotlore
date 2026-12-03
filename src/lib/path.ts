/** `C:\…` or a `\\server\share` UNC path: a path from Windows. */
export function isWindowsPath(path: string): boolean {
  return /^[A-Za-z]:\\/.test(path) || path.startsWith("\\\\");
}

/**
 * Non-empty path components. Windows paths split on `\` and `/`; others
 * on `/` only, since `\` is a legal character in a macOS file name.
 */
export function pathSegments(path: string): string[] {
  const sep = isWindowsPath(path) ? /[/\\]/ : "/";
  return path.split(sep).filter((part) => part.length > 0);
}

export function composeLivePath(rootPath: string, rel: string): string {
  const base = rootPath.replace(/[/\\]+$/, "");
  if (isWindowsPath(rootPath)) {
    // A rel that climbs out (`..`) or names its own root (`C:`, `\x`) is
    // refused: the root itself is shown instead.
    const parts = rel.split(/[/\\]/);
    if (/^[A-Za-z]:/.test(rel) || /^[/\\]/.test(rel) || parts.includes("..")) {
      return rootPath;
    }
    const kept = parts.filter((part) => part !== "" && part !== ".");
    if (kept.length === 0) return rootPath;
    return `${base}\\${kept.join("\\")}`;
  }
  const norm = rel.replace(/\\/g, "/");
  return `${base}/${norm}`;
}

/**
 * Shorten a path from the middle, keeping both ends.
 *
 * A CSS `truncate` drops the tail, which is the part that names the folder —
 * two Google Drive accounts differ only after a long identical prefix.
 */
export function middleEllipsis(path: string, max = 46): string {
  if (path.length <= max) return path;
  const keep = Math.max(0, max - 1);
  const tail = Math.ceil(keep / 2);
  return `${path.slice(0, keep - tail)}…${path.slice(path.length - tail)}`;
}
