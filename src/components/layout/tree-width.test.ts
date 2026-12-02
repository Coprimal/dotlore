import { describe, expect, it } from "vitest";

import { displayTreeWidth } from "./tree-width";

describe("displayTreeWidth", () => {
  it("keeps the preferred width in a wide window", () => {
    expect(displayTreeWidth(400, 1600)).toBe(400);
  });

  it("leaves a 360 px main column at the 880 px minimum window", () => {
    expect(displayTreeWidth(400, 880)).toBe(280);
  });

  it("never goes below the tree minimum in a smaller window", () => {
    expect(displayTreeWidth(400, 700)).toBe(180);
  });
});
