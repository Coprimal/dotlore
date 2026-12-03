import { describe, expect, it } from "vitest";

import { composeLivePath, middleEllipsis } from "./path";

describe("composeLivePath", () => {
  it("joins a rel whose basename equals the root folder name", () => {
    expect(composeLivePath("/x/notes", "notes")).toBe("/x/notes/notes");
  });

  it("joins a Windows root with backslashes", () => {
    expect(composeLivePath("C:\\Users\\x\\proj", ".claude/settings.json")).toBe(
      "C:\\Users\\x\\proj\\.claude\\settings.json",
    );
    expect(composeLivePath("\\\\server\\share\\proj\\", "a/b")).toBe(
      "\\\\server\\share\\proj\\a\\b",
    );
  });

  it("keeps a Windows rel inside its root", () => {
    const root = "C:\\Users\\x\\proj";
    expect(composeLivePath(root, "./a//b/")).toBe("C:\\Users\\x\\proj\\a\\b");
    expect(composeLivePath(root, "a/../../secret")).toBe(root);
    expect(composeLivePath(root, "C:/Windows")).toBe(root);
    expect(composeLivePath(root, "\\server\\share")).toBe(root);
  });
});

describe("middleEllipsis", () => {
  it("leaves a path that already fits", () => {
    expect(middleEllipsis("/Users/thi/Documents", 46)).toBe("/Users/thi/Documents");
  });

  it("keeps both ends so the folder name survives", () => {
    const long =
      "/Users/thi/Library/CloudStorage/GoogleDrive-someone@gmail.com/My Drive";
    const got = middleEllipsis(long, 46);
    expect(got).toHaveLength(46);
    expect(got.startsWith("/Users/thi/Library/")).toBe(true);
    expect(got.endsWith("/My Drive")).toBe(true);
    expect(got).toContain("…");
  });
});
