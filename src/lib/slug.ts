import { pathSegments } from "./path";

/** Lowercase `[a-z0-9-]`, runs of `-` collapsed, ends trimmed. Matches core `sanitize`. */
function sanitize(s: string): string {
  let out = "";
  for (const raw of s) {
    const c = raw.toLowerCase();
    if ((c >= "a" && c <= "z") || (c >= "0" && c <= "9")) {
      out += c;
    } else if (!out.endsWith("-")) {
      out += "-";
    }
  }
  return out.replace(/^-+|-+$/g, "");
}

/**
 * The chosen folder's name, leading dots stripped, then sanitized.
 * `/Users/x/git/dotlore` → `dotlore`, `/a/myproj/.claude` → `claude`,
 * `C:\Users\x\git\dotlore` → `dotlore`.
 */
export function defaultSlug(path: string): string {
  const parts = pathSegments(path);
  const name = (parts.at(-1) ?? "").replace(/^\.+/, "");
  const slug = sanitize(name);
  return slug.length > 0 ? slug : "root";
}

/** `[a-z0-9]+(-[a-z0-9]+)*`, the rule core `check_slug` and `valid_slug` hold slugs to. */
export function isValidSlug(slug: string): boolean {
  return /^[a-z0-9]+(-[a-z0-9]+)*$/.test(slug);
}

/**
 * An epoch directory's name, `e-` + 16 `[a-z0-9]`: core `cloud::epoch_dir_id`,
 * which `add_root` refuses for a new project.
 */
export function isReservedSlug(slug: string): boolean {
  return /^e-[a-z0-9]{16}$/.test(slug);
}
