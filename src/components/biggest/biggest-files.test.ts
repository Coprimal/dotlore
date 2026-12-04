import { describe, expect, it, vi } from "vitest";

import { listRoots, trackedFiles } from "@/lib/ipc";
import type { RootRow, TrackedFile } from "@/lib/types";

import { capNodes, loadBiggest, sizeTree } from "./biggest-files";

vi.mock("@/lib/ipc", () => ({
  listRoots: vi.fn(),
  trackedFiles: vi.fn(),
}));

const listRootsMock = vi.mocked(listRoots);
const trackedFilesMock = vi.mocked(trackedFiles);

function root(slug: string, name: string, linked = true): RootRow {
  return {
    slug,
    path: `/Users/me/${slug}`,
    name,
    is_agent: false,
    linked,
    status: { kind: "Synced" },
  };
}

function file(rel: string, bytes: number): TrackedFile {
  return { rel, bytes, state: "Synced", sensitivity: null };
}

describe("loadBiggest", () => {
  it("ranks linked projects by total bytes and reports failures", async () => {
    listRootsMock.mockResolvedValue([
      root("small", "Small"),
      root("big", "Big"),
      root("empty", "Empty"),
      root("remote", "Remote", false),
      root("broken", "Broken"),
    ]);
    const files: Record<string, TrackedFile[]> = {
      small: [file("a.md", 10)],
      big: [file("x.bin", 500), file("y.md", 5)],
      empty: [],
    };
    trackedFilesMock.mockImplementation(async (slug) => {
      if (slug === "broken") throw new Error("boom");
      return files[slug] ?? [];
    });

    const { projects, failed } = await loadBiggest();

    expect(projects.map((p) => [p.slug, p.bytes])).toEqual([
      ["big", 505],
      ["small", 10],
    ]);
    expect(trackedFilesMock).not.toHaveBeenCalledWith("remote");
    expect(failed).toEqual([{ slug: "broken", displayName: "Broken", error: "boom" }]);
  });
});

describe("sizeTree", () => {
  it("sorts every level by size, largest first, folders and files mixed", () => {
    const nodes = sizeTree([
      file("notes.md", 50),
      file("docs/a.md", 10),
      file("docs/big.pdf", 300),
      file("cache/blob", 100),
    ]);
    expect(nodes.map((n) => [n.name, n.bytes])).toEqual([
      ["docs", 310],
      ["cache", 100],
      ["notes.md", 50],
    ]);
    expect(nodes[0]?.children.map((n) => n.name)).toEqual(["big.pdf", "a.md"]);
  });
});

describe("capNodes", () => {
  it("keeps the first `limit` nodes and sums what it hides", () => {
    const nodes = sizeTree([file("a", 30), file("b", 20), file("c", 10), file("d", 5)]);
    const { shown, hidden, hiddenBytes } = capNodes(nodes, 2);
    expect(shown.map((n) => n.name)).toEqual(["a", "b"]);
    expect(hidden).toBe(2);
    expect(hiddenBytes).toBe(15);
  });
});
