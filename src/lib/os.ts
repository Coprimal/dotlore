export type Platform = "mac" | "windows" | "linux";

/** WebView2 reports `Windows NT …`; WKWebView reports `Macintosh`. */
export function isWindowsUserAgent(ua: string): boolean {
  return /\bWindows\b/.test(ua);
}

/** WebKitGTK reports `X11; Linux …`. Anything unrecognised counts as macOS. */
export function platformFromUserAgent(ua: string): Platform {
  if (isWindowsUserAgent(ua)) return "windows";
  return /\bLinux\b|\bX11\b/.test(ua) ? "linux" : "mac";
}

/** Where the app runs. Read once: the user agent never changes. */
export const platform: Platform =
  typeof navigator === "undefined" ? "mac" : platformFromUserAgent(navigator.userAgent);

export const isMac = platform === "mac";
export const isWindows = platform === "windows";
export const isLinux = platform === "linux";

/** "Finder" / "File Explorer" / "the file manager". */
export function fileManagerName(p: Platform = platform): string {
  return { mac: "Finder", windows: "File Explorer", linux: "the file manager" }[p];
}

/** "this Mac" / "this PC" / "this computer". */
export function thisComputer(p: Platform = platform): string {
  return `this ${computer(p)}`;
}

/** "another Mac" / "another PC" / "another computer". */
export function anotherComputer(p: Platform = platform): string {
  return `another ${computer(p)}`;
}

/** "Mac" / "PC" / "computer". */
export function computer(p: Platform = platform): string {
  return { mac: "Mac", windows: "PC", linux: "computer" }[p];
}

/** "Macs" / "PCs" / "computers". */
export function computers(p: Platform = platform): string {
  return `${computer(p)}s`;
}

/** What Dotlore does, in one sentence. */
export function tagline(p: Platform = platform): string {
  return p === "mac"
    ? "Dotlore syncs your AI config between your Macs."
    : "Dotlore syncs your AI config between your computers.";
}

/** "menu bar" / "system tray": where the status item lives. */
export function menuBarName(p: Platform = platform): string {
  return p === "mac" ? "menu bar" : "system tray";
}

/** "Menu bar" / "System tray", as a title. */
export function menuBarTitle(p: Platform = platform): string {
  return p === "mac" ? "Menu bar" : "System tray";
}

/** Cloud folders to name as examples; iCloud Drive has no Linux client. */
export function cloudFolderExamples(p: Platform = platform): string {
  return p === "linux" ? "Dropbox, Nextcloud" : "iCloud Drive, Google Drive";
}

/** What the git-missing toast's Copy button copies. */
export function gitInstallCopy(p: Platform = platform): string {
  return {
    mac: "xcode-select --install",
    windows: "https://git-scm.com/download/win",
    linux: "https://git-scm.com/download/linux",
  }[p];
}

/** The git-missing toast's title. The Linux tray uses the same string. */
export function gitMissingBanner(p: Platform = platform): string {
  return {
    mac: "git not found — run: xcode-select --install",
    windows: "git not found — install Git for Windows from git-scm.com, then retry",
    linux: "git not found — install git with your package manager, then retry",
  }[p];
}

/** The Errors panel's remedy for a missing git. */
export function gitMissingRemedy(p: Platform = platform): string {
  return {
    mac: "Dotlore needs the system git. Install the Xcode Command Line Tools (xcode-select --install), then retry.",
    windows: "Dotlore needs the system git. Install Git for Windows from git-scm.com, then retry.",
    linux:
      "Dotlore needs the system git. Install git with your package manager (for example: sudo apt install git), then retry.",
  }[p];
}
