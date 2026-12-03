import { describe, expect, it } from "vitest";

import { relativeTime } from "./time";

const NOW = new Date(2026, 9, 17, 12, 0, 0);
const nowSecs = Math.floor(NOW.getTime() / 1000);

describe("relativeTime", () => {
  it("counts minutes and hours back from now", () => {
    expect(relativeTime(nowSecs - 10, NOW)).toBe("Just now");
    expect(relativeTime(nowSecs - 120, NOW)).toBe("2 min ago");
    expect(relativeTime(nowSecs - 3 * 3600, NOW)).toBe("3 h ago");
    expect(relativeTime(nowSecs - 2 * 86400, NOW)).toBe("2 d ago");
  });
});
