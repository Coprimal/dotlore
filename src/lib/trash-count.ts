import { useSyncExternalStore } from "react";

import { listTrash } from "./ipc";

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

/** List the trash again and store its count; a failed listing keeps the last count. */
export async function refreshTrashCount(): Promise<void> {
  try {
    setTrashCount((await listTrash()).length);
  } catch {
    // The Trash view reports listing errors.
  }
}

export function subscribeTrashCount(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function useTrashCount(): number | null {
  return useSyncExternalStore(subscribeTrashCount, getTrashCount, getTrashCount);
}
