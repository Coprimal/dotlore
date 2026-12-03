import { describe, expect, it } from "vitest";

import {
  anotherComputer,
  fileManagerName,
  isWindowsUserAgent,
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
