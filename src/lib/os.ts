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
