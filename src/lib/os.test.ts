import { describe, expect, it } from "vitest";

import {
  anotherComputer,
  computer,
  computers,
  fileManagerName,
  gitInstallCopy,
  gitMissingBanner,
  gitMissingRemedy,
  cloudFolderExamples,
  isWindowsUserAgent,
  menuBarName,
  menuBarTitle,
  platformFromUserAgent,
  tagline,
  thisComputer,
} from "./os";

const MAC_UA =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)";
const WINDOWS_UA =
  "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0";
const LINUX_UA =
  "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";

describe("platformFromUserAgent", () => {
  it.each([
    [MAC_UA, "mac"],
    [WINDOWS_UA, "windows"],
    [LINUX_UA, "linux"],
    [LINUX_UA.replace("x86_64", "aarch64"), "linux"],
    ["", "mac"],
  ])("%s → %s", (ua, platform) => {
    expect(platformFromUserAgent(ua)).toBe(platform);
    expect(isWindowsUserAgent(ua)).toBe(platform === "windows");
  });
});

describe("os phrasings", () => {
  it.each([
    [MAC_UA, "Finder", "this Mac", "another Mac"],
    [WINDOWS_UA, "File Explorer", "this PC", "another PC"],
    [LINUX_UA, "the file manager", "this computer", "another computer"],
  ])("%s → %s, %s, %s", (ua, manager, self, other) => {
    const p = platformFromUserAgent(ua);
    expect(fileManagerName(p)).toBe(manager);
    expect(thisComputer(p)).toBe(self);
    expect(anotherComputer(p)).toBe(other);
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
    [
      LINUX_UA,
      "computer",
      "computers",
      "Dotlore syncs your AI config between your computers.",
      "system tray",
      "System tray",
      "https://git-scm.com/download/linux",
      "git not found — install git with your package manager, then retry",
      "Dotlore needs the system git. Install git with your package manager (for example: sudo apt install git), then retry.",
    ],
  ])("%s → %s, %s", (ua, one, many, line, bar, barTitle, copy, banner, remedy) => {
    const p = platformFromUserAgent(ua);
    expect(computer(p)).toBe(one);
    expect(computers(p)).toBe(many);
    expect(tagline(p)).toBe(line);
    expect(menuBarName(p)).toBe(bar);
    expect(menuBarTitle(p)).toBe(barTitle);
    expect(gitInstallCopy(p)).toBe(copy);
    expect(gitMissingBanner(p)).toBe(banner);
    expect(gitMissingRemedy(p)).toBe(remedy);
  });
});

describe("cloudFolderExamples", () => {
  it("leaves iCloud out on Linux only", () => {
    expect(cloudFolderExamples("mac")).toBe("iCloud Drive, Google Drive");
    expect(cloudFolderExamples("windows")).toBe("iCloud Drive, Google Drive");
    expect(cloudFolderExamples("linux")).toBe("Dropbox, Nextcloud");
  });
});
