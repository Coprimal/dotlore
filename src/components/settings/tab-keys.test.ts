import { describe, expect, it } from "vitest";

import { nextTab } from "./tab-keys";

const ids = ["a", "b", "c"];

describe("nextTab", () => {
  it.each([
    ["ArrowRight", "a", "b"],
    ["ArrowRight", "c", "a"],
    ["ArrowLeft", "a", "c"],
    ["Home", "c", "a"],
    ["End", "a", "c"],
    ["Enter", "a", null],
  ])("%s from %s goes to %s", (key, current, expected) => {
    expect(nextTab(ids, current, key)).toBe(expected);
  });
});
