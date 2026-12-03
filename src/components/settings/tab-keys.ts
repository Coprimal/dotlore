/**
 * WAI-ARIA tabs keys: ←/→ move to the previous/next tab and wrap, Home/End
 * jump to the first/last tab. Any other key, or an unknown `current`, is null.
 */
export function nextTab<T extends string>(ids: readonly T[], current: T, key: string): T | null {
  const index = ids.indexOf(current);
  if (index < 0) return null;
  switch (key) {
    case "ArrowRight":
      return ids[(index + 1) % ids.length] ?? null;
    case "ArrowLeft":
      return ids[(index - 1 + ids.length) % ids.length] ?? null;
    case "Home":
      return ids[0] ?? null;
    case "End":
      return ids[ids.length - 1] ?? null;
    default:
      return null;
  }
}
