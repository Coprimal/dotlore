/** "Just now", "N min ago", "N h ago", "N d ago", then the date. */
export function relativeTime(secs: number, now: Date): string {
  const mins = Math.floor((now.getTime() / 1000 - secs) / 60);
  if (mins < 1) return "Just now";
  if (mins < 60) return `${mins} min ago`;
  const hours = Math.floor(mins / 60);
  if (hours < 24) return `${hours} h ago`;
  const days = Math.floor(hours / 24);
  if (days < 30) return `${days} d ago`;
  return new Date(secs * 1000).toLocaleDateString();
}
