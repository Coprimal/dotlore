import { describe, expect, it } from "vitest";

import type { TreeNode } from "@/lib/tree";

import { nextTreeFocus, visibleTreeRows } from "./tree-keys";

function node(path: string, children?: TreeNode[]): TreeNode {
  return {
    name: path.split("/").at(-1) ?? path,
    path,
    kind: children ? "folder" : "file",
    children: children ?? [],
    bytes: 0,
    state: "Synced",
  };
}

// docs/ is open, docs/sub/ is closed, so docs/sub/b.md is not a visible row.
const tree = [
  node("docs", [node("docs/a.md"), node("docs/sub", [node("docs/sub/b.md")])]),
  node("CLAUDE.md"),
];
const rows = visibleTreeRows(tree, (path) => path === "docs");

describe("visibleTreeRows", () => {
  it("lists only rows under open folders, in display order", () => {
    expect(rows.map((row) => row.path)).toEqual(["docs", "docs/a.md", "docs/sub", "CLAUDE.md"]);
  });
});

describe("nextTreeFocus", () => {
  it.each([
    ["ArrowDown", "docs", { kind: "focus", path: "docs/a.md" }],
    ["ArrowDown", "CLAUDE.md", null],
    ["ArrowUp", "docs/a.md", { kind: "focus", path: "docs" }],
    ["ArrowUp", "docs", null],
    ["ArrowRight", "docs/sub", { kind: "toggle", path: "docs/sub" }],
    ["ArrowRight", "docs", { kind: "focus", path: "docs/a.md" }],
    ["ArrowRight", "docs/a.md", null],
    ["ArrowLeft", "docs", { kind: "toggle", path: "docs" }],
    ["ArrowLeft", "docs/sub", { kind: "focus", path: "docs" }],
    ["ArrowLeft", "docs/a.md", { kind: "focus", path: "docs" }],
    ["ArrowLeft", "CLAUDE.md", null],
  ])("%s on %s", (key, current, expected) => {
    expect(nextTreeFocus(rows, current, key)).toEqual(expected);
  });

  it("moves to the parent on ← when folders cannot be collapsed (a filter is on)", () => {
    const open = visibleTreeRows(tree, () => true);
    expect(nextTreeFocus(open, "docs/sub", "ArrowLeft", { canToggle: false })).toEqual({
      kind: "focus",
      path: "docs",
    });
  });
});
