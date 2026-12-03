import { describe, expect, it } from "vitest";

import {
  anotherComputer,
  computer,
  computers,
  fileManagerName,
  gitInstallCopy,
  gitMissingBanner,
  gitMissingRemedy,
  isWindowsUserAgent,
  menuBarName,
  menuBarTitle,
  tagline,
  thisComputer,
} from "./os";

const MAC_UA =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)";
const WINDOWS_UA =
  "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0";

describe("os phrasings", () => {
  it.each([
    [MAC_UA, "Finder", "this Mac", "another Mac"],
    [WINDOWS_UA, "File Explorer", "this PC", "another PC"],
  ])("%s → %s, %s, %s", (ua, manager, self, other) => {
    const windows = isWindowsUserAgent(ua);
    expect(fileManagerName(windows)).toBe(manager);
    expect(thisComputer(windows)).toBe(self);
    expect(anotherComputer(windows)).toBe(other);
  });
});

describe("os wording", () => {
  it.each([
    [
      MAC_UA,
      "Mac",
      "Macs",
      "Dotlore syncs your AI config between your Macs.",
      "menu bar",
      "Menu bar",
      "xcode-select --install",
      "git not found — run: xcode-select --install",
      "Dotlore needs the system git. Install the Xcode Command Line Tools (xcode-select --install), then retry.",
    ],
    [
      WINDOWS_UA,
      "PC",
      "PCs",
      "Dotlore syncs your AI config between your computers.",
      "system tray",
      "System tray",
      "https://git-scm.com/download/win",
      "git not found — install Git for Windows from git-scm.com, then retry",
      "Dotlore needs the system git. Install Git for Windows from git-scm.com, then retry.",
    ],
  ])("%s → %s, %s", (ua, one, many, line, bar, barTitle, copy, banner, remedy) => {
    const windows = isWindowsUserAgent(ua);
    expect(computer(windows)).toBe(one);
    expect(computers(windows)).toBe(many);
    expect(tagline(windows)).toBe(line);
    expect(menuBarName(windows)).toBe(bar);
    expect(menuBarTitle(windows)).toBe(barTitle);
    expect(gitInstallCopy(windows)).toBe(copy);
    expect(gitMissingBanner(windows)).toBe(banner);
    expect(gitMissingRemedy(windows)).toBe(remedy);
  });
});
