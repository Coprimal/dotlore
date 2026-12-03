import { describe, expect, it } from "vitest";

import { firstConflictOpener } from "./first-conflict";
import type { ConflictView } from "./types";

function deferred() {
  let resolve!: (views: ConflictView[]) => void;
  const promise = new Promise<ConflictView[]>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

function conflict(live: string): ConflictView {
  return {
    live,
    sibling: `${live}.sib`,
    loserId8: "11111111",
    loserName: "studio",
    loserIsMe: false,
  };
}

describe("firstConflictOpener", () => {
  it("reacts before the fetch and drops a fetch a newer click overtook", async () => {
    const log: string[] = [];
    const fetches = new Map<string, ReturnType<typeof deferred>>();
    const opener = firstConflictOpener({
      begin: (slug) => log.push(`begin ${slug}`),
      fetch: (slug) => {
        const pending = deferred();
        fetches.set(slug, pending);
        return pending.promise;
      },
      open: (slug, rel) => log.push(`open ${slug} ${rel}`),
      fallback: (slug) => log.push(`fallback ${slug}`),
    });

    const first = opener.start("notes");
    // Selection and placeholder are set while the conflicts are still loading.
    expect(log).toEqual(["begin notes"]);

    const second = opener.start("work");
    fetches.get("notes")!.resolve([conflict("a.md")]);
    await first;
    // The older fetch landed after a newer click: it must not navigate.
    expect(log).toEqual(["begin notes", "begin work"]);

    fetches.get("work")!.resolve([]);
    await second;
    expect(log).toEqual(["begin notes", "begin work", "fallback work"]);

    const third = opener.start("notes");
    fetches.get("notes")!.resolve([conflict("b.md"), conflict("c.md")]);
    await third;
    expect(log.at(-1)).toBe("open notes b.md");

    const fourth = opener.start("notes");
    opener.cancel();
    fetches.get("notes")!.resolve([conflict("d.md")]);
    await fourth;
    // A click elsewhere cancels: nothing after its begin.
    expect(log.at(-1)).toBe("begin notes");
  });
});
