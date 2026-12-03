import type { SensitiveMatch } from "@/lib/ipc";

/**
 * Anchored gitignore line for `rel`: glob metacharacters escaped, and each
 * trailing whitespace character wrapped in a one-character `{c}` group so the
 * backend's `str::trim` (which also strips U+0085) cannot drop it. Not `[c]`:
 * the backend's globset matches a bracket class one byte at a time, so a
 * multi-byte character such as NBSP never matches inside one.
 */
export function sensitivePatternFor(rel: string): string {
  const [, body, trailing] = /^([\s\S]*?)([\s\u0085]*)$/.exec(rel)!;
  const escaped = body.replace(/[\\*?[\]{}]/g, "\\$&");
  return `/${escaped}${[...trailing].map((c) => `{${c}}`).join("")}`;
}

/** `patterns` with `pattern` appended, or the same list when a line already matches it. */
export function withSensitivePattern(patterns: string[], pattern: string): string[] {
  const wanted = pattern.trim();
  if (patterns.some((line) => line.trim() === wanted)) return patterns;
  return [...patterns, pattern];
}

/** `patterns` without the lines equal to `pattern`, or the same list when none is. */
export function withoutSensitivePattern(patterns: string[], pattern: string): string[] {
  const wanted = pattern.trim();
  if (!patterns.some((line) => line.trim() === wanted)) return patterns;
  return patterns.filter((line) => line.trim() !== wanted);
}

/** Whether the custom list holds the exact line "Mark as sensitive" adds for `rel`. */
export function markedPatternListed(rel: string, customPatterns: readonly string[]): boolean {
  const wanted = sensitivePatternFor(rel).trim();
  return customPatterns.some((line) => line.trim() === wanted);
}

/**
 * Unmark is offered only for a path that "Mark as sensitive" marked: the
 * custom list holds the exact line `sensitivePatternFor(rel)`, and the
 * backend's `sensitive_match` says no builtin pattern matches the path
 * (builtins stay fixed). Another custom line that also matches keeps the
 * file sensitive after Unmark.
 */
export function canUnmarkSensitive(
  rel: string,
  customPatterns: readonly string[],
  match: SensitiveMatch,
): boolean {
  return markedPatternListed(rel, customPatterns) && !match.builtin;
}

/**
 * The list Mark's Undo writes: `current` without `pattern`, or null when
 * `current` is no longer exactly the list Mark wrote (`written`). Something
 * else changed the list since, and an Undo must never remove a line added by
 * hand in Settings.
 */
export function undoMarkPatterns(
  current: readonly string[],
  written: readonly string[],
  pattern: string,
): string[] | null {
  const same =
    current.length === written.length &&
    current.every((line, index) => line.trim() === written[index].trim());
  if (!same) return null;
  return withoutSensitivePattern([...current], pattern);
}
