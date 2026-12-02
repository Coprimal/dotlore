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

/**
 * Unmark is offered only for a path that "Mark as sensitive" marked: the
 * custom list holds the exact line `sensitivePatternFor(rel)` and no builtin
 * pattern matches the path (builtins stay fixed). Another custom line that
 * also matches keeps the file sensitive after Unmark.
 */
export function canUnmarkSensitive(
  rel: string,
  customPatterns: readonly string[],
  builtinPatterns: readonly string[],
): boolean {
  const wanted = sensitivePatternFor(rel).trim();
  if (!customPatterns.some((line) => line.trim() === wanted)) return false;
  return !builtinMatches(rel, builtinPatterns);
}

/**
 * The backend's builtin check for the shape `SECRET_PATTERNS` has: slash-free
 * lines with `*` / `?` wildcards and `!` negations. Like gitignore's
 * `matched_path_or_any_parents`, the file name is tried first, then each
 * parent folder name; at each level the last matching line wins. Only decides
 * whether a menu item shows: the backend keeps the builtin floor.
 */
function builtinMatches(rel: string, patterns: readonly string[]): boolean {
  const lines = patterns.map((line) => {
    const negated = line.startsWith("!");
    return { negated, glob: globRegex(negated ? line.slice(1) : line) };
  });
  const segments = rel.split("/");
  for (let level = segments.length - 1; level >= 0; level -= 1) {
    for (let index = lines.length - 1; index >= 0; index -= 1) {
      if (lines[index].glob.test(segments[level])) return !lines[index].negated;
    }
  }
  return false;
}

function globRegex(glob: string): RegExp {
  const body = glob
    .replace(/[.+^${}()|[\]\\]/g, "\\$&")
    .replace(/\*/g, "[^/]*")
    .replace(/\?/g, "[^/]");
  return new RegExp(`^${body}$`);
}
