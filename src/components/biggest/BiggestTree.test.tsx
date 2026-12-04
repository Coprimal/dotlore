import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, describe, expect, it, vi } from "vitest";

import type { TrackedFile } from "@/lib/types";

import { BIGGEST_LIMIT, sizeTree, type BiggestProject } from "./biggest-files";
import { BiggestTree } from "./BiggestTree";

const { items } = vi.hoisted(() => ({
  items: [] as Array<{ label: string; onClick?: () => void }>,
}));

// A closed menu renders nothing; flatten it so its items show up.
vi.mock("@/components/ui/context-menu", () => ({
  ContextMenu: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  ContextMenuTrigger: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  ContextMenuContent: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  ContextMenuSeparator: () => <hr />,
  ContextMenuItem: (props: { children: ReactNode; onClick?: () => void }) => {
    if (typeof props.children === "string") {
      items.push({ label: props.children, onClick: props.onClick });
    }
    return <div role="menuitem">{props.children}</div>;
  },
}));

function file(rel: string, bytes: number, state: TrackedFile["state"] = "Synced"): TrackedFile {
  return { rel, bytes, state, sensitivity: null };
}

function project(files: TrackedFile[]): BiggestProject {
  return {
    slug: "notes",
    displayName: "Notes",
    root: "/Users/me/notes",
    bytes: files.reduce((sum, f) => sum + f.bytes, 0),
    files,
    tree: sizeTree(files),
  };
}

function render(files: TrackedFile[], onUntrack = vi.fn()) {
  items.length = 0;
  const html = renderToStaticMarkup(
    <BiggestTree
      projects={[project(files)]}
      maxFileBytes={50 * 1024 * 1024}
      selection={null}
      onSelect={() => {}}
      onOpenProject={() => {}}
      canUntrack={() => true}
      untrackDisabled={false}
      onUntrack={onUntrack}
    />,
  );
  return { html, onUntrack };
}

describe("BiggestTree", () => {
  beforeEach(() => {
    items.length = 0;
  });

  it("lists the project, then its top level largest first, with sizes", () => {
    const { html } = render([file("small.md", 10), file("cache/blob", 4096)]);
    const cache = html.indexOf(">cache<");
    expect(html.indexOf(">Notes<")).toBeLessThan(cache);
    expect(cache).toBeLessThan(html.indexOf(">small.md<"));
    expect(html).toContain("4.0 KB");
  });

  it("offers Untrack on a folder and on a file, with the right kind", () => {
    const { onUntrack } = render([file("a.md", 10), file("cache/blob", 20)]);
    const untracks = items.filter((item) => item.label === "Untrack");
    expect(untracks).toHaveLength(2);
    untracks.forEach((item) => item.onClick?.());
    expect(onUntrack.mock.calls).toEqual([
      ["notes", "cache", "folder"],
      ["notes", "a.md", "file"],
    ]);
  });

  it("flags a file too large to sync", () => {
    const { html } = render([file("huge.bin", 999, "TooLarge")]);
    expect(html).toContain("Too large to sync");
  });

  it("folds what is past the row limit into one line", () => {
    const files = Array.from({ length: BIGGEST_LIMIT + 2 }, (_, i) => file(`f${i}`, 100 + i));
    const { html } = render(files);
    expect(html).toContain("2 smaller items");
  });
});
