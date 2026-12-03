import { describe, expect, it } from "vitest";

import { defaultSlug } from "./slug";

describe("defaultSlug", () => {
  /** The slug picks the cloud project a device joins: same folder name, same slug. */
  it.each([
    ["/Users/x/git/proj", "proj"],
    ["C:\\Users\\x\\git\\proj", "proj"],
    ["C:\\Users\\thi\\DotloreQA\\windows-build\\smoke-root", "smoke-root"],
    ["C:\\Users\\x\\.claude", "claude"],
    ["\\\\server\\share\\proj\\", "proj"],
    // A backslash is a legal character in a Mac folder name.
    ["/Users/x/a\\b", "a-b"],
  ])("%s → %s", (path, slug) => {
    expect(defaultSlug(path)).toBe(slug);
  });
});
