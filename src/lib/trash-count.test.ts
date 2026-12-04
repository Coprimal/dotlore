import { describe, expect, it, vi } from "vitest";

import { listTrash } from "./ipc";
import {
  getTrashCount,
  refreshTrashCount,
  setTrashCount,
  subscribeTrashCount,
} from "./trash-count";

vi.mock("./ipc", () => ({ listTrash: vi.fn() }));

describe("trash count store", () => {
  it("starts unknown, then notifies on each change", () => {
    expect(getTrashCount()).toBeNull();
    const listener = vi.fn();
    const stop = subscribeTrashCount(listener);
    setTrashCount(3);
    setTrashCount(3);
    setTrashCount(0);
    stop();
    setTrashCount(5);
    expect(listener).toHaveBeenCalledTimes(2);
    expect(getTrashCount()).toBe(5);
  });
});

describe("refreshTrashCount", () => {
  it("sets the count from a fresh listing", async () => {
    vi.mocked(listTrash).mockResolvedValue([
      { slug: "a", root: null, passes: [] },
      { slug: "b", root: null, passes: [] },
    ]);
    await refreshTrashCount();
    expect(getTrashCount()).toBe(2);
  });

  it("keeps the last count when the listing fails", async () => {
    setTrashCount(7);
    vi.mocked(listTrash).mockRejectedValue(new Error("boom"));
    await refreshTrashCount();
    expect(getTrashCount()).toBe(7);
  });
});
