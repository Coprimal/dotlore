export const SIDEBAR_W = 240;
export const TREE_MIN = 180;
export const TREE_MAX = 480;
/** Room kept for the main column (file header path and its icons). */
const MAIN_MIN = 360;

/** The tree width to show: the user's preference, narrowed so the main
 *  column keeps MAIN_MIN in a small window, but never below TREE_MIN. */
export function displayTreeWidth(preferred: number, windowWidth: number): number {
  const room = windowWidth - SIDEBAR_W - MAIN_MIN;
  return Math.max(TREE_MIN, Math.min(preferred, TREE_MAX, room));
}
