/** WebView2 reports `Windows NT …`; WKWebView reports `Macintosh`. */
export function isWindowsUserAgent(ua: string): boolean {
  return /\bWindows\b/.test(ua);
}

/** The app runs on Windows. Read once: the user agent never changes. */
export const isWindows =
  typeof navigator !== "undefined" && isWindowsUserAgent(navigator.userAgent);

/** "Finder" / "File Explorer". */
export function fileManagerName(windows = isWindows): string {
  return windows ? "File Explorer" : "Finder";
}

/** "this Mac" / "this PC". */
export function thisComputer(windows = isWindows): string {
  return windows ? "this PC" : "this Mac";
}

/** "another Mac" / "another PC". */
export function anotherComputer(windows = isWindows): string {
  return windows ? "another PC" : "another Mac";
}

/** "Mac" / "PC". */
export function computer(windows = isWindows): string {
  return windows ? "PC" : "Mac";
}

/** "Macs" / "PCs". */
export function computers(windows = isWindows): string {
  return windows ? "PCs" : "Macs";
}

/** What Dotlore does, in one sentence. */
export function tagline(windows = isWindows): string {
  return windows
    ? "Dotlore syncs your AI config between your computers."
    : "Dotlore syncs your AI config between your Macs.";
}

/** "menu bar" / "system tray": where the status item lives. */
export function menuBarName(windows = isWindows): string {
  return windows ? "system tray" : "menu bar";
}

/** "Menu bar" / "System tray", as a title. */
export function menuBarTitle(windows = isWindows): string {
  return windows ? "System tray" : "Menu bar";
}

/** What the git-missing toast's Copy button copies. */
export function gitInstallCopy(windows = isWindows): string {
  return windows ? "https://git-scm.com/download/win" : "xcode-select --install";
}

/** The git-missing toast's title. */
export function gitMissingBanner(windows = isWindows): string {
  return windows
    ? "git not found — install Git for Windows from git-scm.com, then retry"
    : "git not found — run: xcode-select --install";
}

/** The Errors panel's remedy for a missing git. */
export function gitMissingRemedy(windows = isWindows): string {
  return windows
    ? "Dotlore needs the system git. Install Git for Windows from git-scm.com, then retry."
    : "Dotlore needs the system git. Install the Xcode Command Line Tools (xcode-select --install), then retry.";
}
