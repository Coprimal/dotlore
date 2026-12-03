import { computers, menuBarName, menuBarTitle, thisComputer } from "@/lib/os";

/** Where the legend card sits relative to its target; `center` has no target. */
export type TourPlacement = "right" | "left" | "top" | "bottom" | "center";

/** What the card shows below its text. */
export type TourExtra = "menu-bar" | "icon-legend";

export type TourStep = {
  /** Also the `data-tour` value of the element the step points at. */
  id: string;
  title: string;
  text: string;
  placement: TourPlacement;
  extra?: TourExtra;
};

/** The `data-tour` selector of a step's target. */
export function tourTarget(id: string): string {
  return `[data-tour="${id}"]`;
}

export const TOUR_STEPS: TourStep[] = [
  {
    id: "projects",
    title: "Your projects",
    text: "Every folder Dotlore syncs is listed here, with a dot that shows its sync state. Click one to see its files.",
    placement: "right",
  },
  {
    id: "add-project",
    title: "Add a project",
    text: `Pick a project folder on ${thisComputer()}. Dotlore starts syncing its AI config, such as CLAUDE.md and .claude/, without touching the project's git history.`,
    placement: "right",
  },
  {
    id: "search",
    title: "Search",
    text: "Type part of a name to filter your projects.",
    placement: "right",
  },
  {
    id: "project-header",
    title: "The project",
    text: "The selected project, its sync state and its actions: sync now, star it, or remove it from Dotlore.",
    placement: "bottom",
  },
  {
    id: "file-tree",
    title: "Synced files",
    text: "The files Dotlore keeps in sync for this project. Each row shows its size and a dot for its state.",
    placement: "right",
  },
  {
    id: "file-viewer",
    title: "File viewer",
    text: `Read the selected file here. When two ${computers()} changed the same file, this is where you choose what to keep.`,
    placement: "left",
  },
  {
    id: "sensitive",
    title: "Sensitive files",
    text: "Files that may hold secrets, such as API keys, across all your projects. With encryption on, Dotlore encrypts them before they reach the cloud folder.",
    placement: "right",
  },
  {
    id: "trash",
    title: "Trash",
    text: "When a sync replaces or deletes a file, Dotlore keeps the old copy here first, so you can restore it.",
    placement: "right",
  },
  {
    id: "attention",
    title: "Errors and conflicts",
    text: `These items appear only when something needs you: a project that stopped syncing, or a file changed on two ${computers()} at once.`,
    placement: "right",
  },
  {
    id: "footer",
    title: "Cloud folder and status",
    text: "The cloud folder Dotlore syncs through, and whether everything is synced and uploaded by your cloud app.",
    placement: "top",
  },
  {
    id: "settings",
    title: "Settings",
    text: "Change the cloud folder, the patterns Dotlore tracks, size limits, encryption, and more.",
    placement: "bottom",
  },
  {
    id: "menu-bar",
    title: menuBarTitle(),
    text: `Dotlore keeps running in the ${menuBarName()} when the window is closed. Its menu opens the window, syncs now, locks or unlocks encrypted files, and quits Dotlore.`,
    placement: "center",
    extra: "menu-bar",
  },
  {
    id: "icon-legend",
    title: "Icons and marks",
    text: "What each icon and status mark in the window means.",
    placement: "center",
    extra: "icon-legend",
  },
];
