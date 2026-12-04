import { describe, expect, it, vi } from "vitest";

import { getTrashCount, setTrashCount, subscribeTrashCount } from "./trash-count";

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
