import { describe, expect, it } from "vitest";

import {
  canUnmarkSensitive,
  sensitivePatternFor,
  undoMarkPatterns,
  withSensitivePattern,
  withoutSensitivePattern,
} from "./sensitive-pattern";

describe("sensitivePatternFor", () => {
  it("anchors a plain rel at the root", () => {
    expect(sensitivePatternFor("CLAUDE.md")).toBe("/CLAUDE.md");
    expect(sensitivePatternFor(".claude/a.json")).toBe("/.claude/a.json");
  });

  it("escapes glob metacharacters", () => {
    expect(sensitivePatternFor("a/b[1]*.json")).toBe("/a/b\\[1\\]\\*.json");
    expect(sensitivePatternFor("what?.md")).toBe("/what\\?.md");
    expect(sensitivePatternFor("a\\b.md")).toBe("/a\\\\b.md");
  });

  it("escapes braces so they are not read as alternation", () => {
    expect(sensitivePatternFor("a{b,c}.md")).toBe("/a\\{b,c\\}.md");
  });

  it("wraps each trailing whitespace character in a brace group so trimming keeps it", () => {
    expect(sensitivePatternFor("x ")).toBe("/x{ }");
    expect(sensitivePatternFor("a b  ")).toBe("/a b{ }{ }");
    expect(sensitivePatternFor("t\t\u00a0")).toBe("/t{\t}{\u00a0}");
    expect(sensitivePatternFor("n\u0085")).toBe("/n{\u0085}");
  });

  it("escapes metacharacters before trailing whitespace without re-escaping the group", () => {
    expect(sensitivePatternFor("[x] ")).toBe("/\\[x\\]{ }");
  });
});

describe("withSensitivePattern", () => {
  it("appends a new pattern at the end", () => {
    expect(withSensitivePattern(["*.key"], "/a.json")).toEqual(["*.key", "/a.json"]);
  });

  it("returns the same list when the pattern is already present", () => {
    const patterns = ["*.key", "  /a.json  "];
    expect(withSensitivePattern(patterns, "/a.json")).toBe(patterns);
  });
});

describe("withoutSensitivePattern", () => {
  it("removes only that line, never a builtin or an unrelated custom line", () => {
    const patterns = ["*.key", "secrets*", "!secrets*.md", "*.md", "/notes/plan.md"];
    expect(withoutSensitivePattern(patterns, "/notes/plan.md")).toEqual([
      "*.key",
      "secrets*",
      "!secrets*.md",
      "*.md",
    ]);
    expect(withoutSensitivePattern(patterns, "/other.md")).toBe(patterns);
  });
});

describe("canUnmarkSensitive", () => {
  const notBuiltin = { builtin: false, custom: true };

  it("is eligible when the exact Mark line is listed and the backend says no builtin matches", () => {
    for (const rel of ["notes/plan.md", "secrets.md", "a b "]) {
      expect(canUnmarkSensitive(rel, ["*.pem", sensitivePatternFor(rel)], notBuiltin), rel).toBe(
        true,
      );
    }
  });

  it("is not eligible when the backend says a builtin matches the path", () => {
    const rel = "certs/server.key";
    expect(
      canUnmarkSensitive(rel, [sensitivePatternFor(rel)], { builtin: true, custom: true }),
    ).toBe(false);
  });

  it("is not eligible when only an unrelated custom pattern matches", () => {
    expect(canUnmarkSensitive("notes/plan.md", ["*.md", "/notes/", "/plan.md"], notBuiltin)).toBe(
      false,
    );
  });
});

describe("undoMarkPatterns", () => {
  const before = ["*.key", "secrets*"];
  const written = [...before, "/notes/plan.md"];

  it("drops the marked line when the list is still the one Mark wrote", () => {
    expect(undoMarkPatterns(written, written, "/notes/plan.md")).toEqual(before);
  });

  it("refuses when the list changed since, so a line added in Settings is never removed", () => {
    expect(undoMarkPatterns([...written, "*.md"], written, "/notes/plan.md")).toBeNull();
    expect(undoMarkPatterns(before, written, "/notes/plan.md")).toBeNull();
  });
});
