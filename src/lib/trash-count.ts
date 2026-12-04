import { useSyncExternalStore } from "react";

/** Top-level items (projects) in the trash; `null` until the first listing. */
let count: number | null = null;
const listeners = new Set<() => void>();

export function getTrashCount(): number | null {
  return count;
}

export function setTrashCount(next: number): void {
  if (next === count) return;
  count = next;
  for (const listener of listeners) listener();
}

export function subscribeTrashCount(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function useTrashCount(): number | null {
  return useSyncExternalStore(subscribeTrashCount, getTrashCount, getTrashCount);
}
