import { describe, expect, it } from "vitest";

import { friendlyError } from "./errors";

describe("friendlyError", () => {
  it("names a missing git before the OS error it wraps", () => {
    const raw =
      'failed to spawn git ["status"]: No such file or directory (os error 2)';
    const { title, detail } = friendlyError(raw);
    expect(title).toMatch(/^git not found/);
    expect(detail).toBe(raw);
  });

  it("falls back to the first line and keeps the raw text", () => {
    const raw = "merge refused: staging is dirty\nsee the log for details";
    expect(friendlyError(raw)).toEqual({
      title: "merge refused: staging is dirty",
      detail: raw,
    });
  });
});
