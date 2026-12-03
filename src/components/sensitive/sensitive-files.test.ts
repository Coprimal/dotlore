import { describe, expect, it, vi } from "vitest";

import { listRoots, trackedFiles } from "@/lib/ipc";
import type { RootRow, TrackedFile } from "@/lib/types";

import { loadSensitiveFiles, sensitiveReloadKey } from "./sensitive-files";

vi.mock("@/lib/ipc", () => ({
  listRoots: vi.fn(),
  trackedFiles: vi.fn(),
}));

const listRootsMock = vi.mocked(listRoots);
const trackedFilesMock = vi.mocked(trackedFiles);

function root(slug: string, name: string): RootRow {
  return {
    slug,
    path: `/Users/me/${slug}`,
    name,
    is_agent: false,
    linked: true,
    status: { kind: "Synced" },
  };
}

function file(rel: string, sensitivity: TrackedFile["sensitivity"]): TrackedFile {
  return { rel, bytes: 10, state: "Synced", sensitivity };
}

describe("loadSensitiveFiles", () => {
  it("lists only Secret files, grouped by project, sorted by name then path", async () => {
    listRootsMock.mockResolvedValue([
      root("beta", "Gamma"),
      root("plain", "Plain"),
      root("zeta", "Alpha"),
    ]);
    const files: Record<string, TrackedFile[]> = {
      beta: [file("src/key.pem", "secret"), file("app.env", "secret")],
      plain: [file("mcp.json", "tokenHint"), file("CLAUDE.md", null)],
      zeta: [
        file("notes.md", null),
        file("config.json", "tokenHint"),
        file("id_rsa", "secret"),
      ],
    };
    trackedFilesMock.mockImplementation(async (slug) => files[slug]);

    const { projects: groups, failed } = await loadSensitiveFiles();

    expect(failed).toEqual([]);
    expect(groups).toEqual([
      {
        slug: "zeta",
        displayName: "Alpha",
        root: "/Users/me/zeta",
        files: [file("id_rsa", "secret")],
      },
      {
        slug: "beta",
        displayName: "Gamma",
        root: "/Users/me/beta",
        files: [file("app.env", "secret"), file("src/key.pem", "secret")],
      },
    ]);
  });

  it("reports a project whose tracked files fail to load instead of dropping it", async () => {
    listRootsMock.mockResolvedValue([root("broken", "Broken"), root("ok", "Ok")]);
    trackedFilesMock.mockImplementation(async (slug) => {
      if (slug === "broken") throw new Error("root missing");
      return [file("app.env", "secret")];
    });

    const { projects, failed } = await loadSensitiveFiles();

    expect(projects.map((g) => g.slug)).toEqual(["ok"]);
    expect(failed).toEqual([{ slug: "broken", displayName: "Broken", error: "root missing" }]);
  });
});

describe("sensitiveReloadKey", () => {
  it("stays put when a cycle leaves every rev unchanged, and moves with a rev", () => {
    const rows = [
      { ...root("alpha", "Alpha"), rev: "1" },
      { ...root("beta", "Beta"), rev: "2" },
    ];
    const key = sensitiveReloadKey(rows);

    // A cycle start pushes a new status with the same rev.
    const checking = rows.map((row): RootRow => ({ ...row, status: { kind: "Checking" } }));
    expect(sensitiveReloadKey(checking)).toBe(key);
    expect(sensitiveReloadKey([rows[0], { ...rows[1], rev: "3" }])).not.toBe(key);
  });
});
