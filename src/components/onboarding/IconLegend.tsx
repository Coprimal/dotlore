import {
  ArchiveRestore,
  Check,
  CircleAlert,
  ChevronDown,
  ChevronUp,
  CircleHelp,
  Download,
  EllipsisVertical,
  Eye,
  EyeOff,
  FolderOpen,
  History,
  Info,
  KeyRound,
  LayoutGrid,
  Link,
  Maximize2,
  Minimize2,
  Moon,
  Plus,
  RefreshCw,
  ScrollText,
  Search,
  Settings,
  Star,
  Sun,
  Trash2,
  TriangleAlert,
  WrapText,
  type LucideIcon,
} from "lucide-react";
import type { ReactNode } from "react";

import { SidebarItem } from "@/components/sidebar/SidebarItem";
import { formatBytes } from "@/components/tree/entries";
import { SensitivityMark, sensitiveNameClass } from "@/components/tree/SensitivityMark";
import { weightClass } from "@/components/tree/TreeNode";
import { Badge } from "@/components/ui/badge";
import { buttonVariants } from "@/components/ui/button";
import { DEMO_CONFLICTS, DEMO_ROOT } from "@/lib/demo";
import { anotherComputer, computer, computers } from "@/lib/os";
import type { RootStatus } from "@/lib/types";
import { cn } from "@/lib/utils";

// Inventory of what the window shows (sidebar, tree, main, layout, sensitive,
// trash, plus the title bar's Settings gear). Decorative chevrons (carets
// beside a label), close and spinner icons are left out.

type LegendRow = { sample: ReactNode; meaning: string };

const MB = 1024 * 1024;
const noop = () => {};

function icon(Icon: LucideIcon, className?: string): ReactNode {
  return <Icon aria-hidden className={cn("size-4 text-muted-foreground", className)} />;
}

/** A project row in the sidebar, with its status dot. */
function rootRow(kind: RootStatus["kind"]): ReactNode {
  return (
    <span className="block w-40">
      <SidebarItem label={DEMO_ROOT.name} statusKind={kind} onClick={noop} />
    </span>
  );
}

/** The dot a file row shows in the tree (copied: `TreeNode` does not export its `StatusMark`). */
function fileDot(className: string): ReactNode {
  return <span aria-hidden className={cn("size-2 rounded-full", className)} />;
}

function size(bytes: number, weight: Parameters<typeof weightClass>[0]): ReactNode {
  return (
    <span className={cn("tabular-nums text-xs", weightClass(weight))}>{formatBytes(bytes)}</span>
  );
}

const SYNC_STATE: LegendRow[] = [
  { sample: rootRow("Synced"), meaning: "Project synced" },
  {
    sample: rootRow("Checking"),
    meaning: "Project syncing, retrying, or waiting for cloud files",
  },
  { sample: rootRow("Conflicts"), meaning: "Project has conflicts" },
  { sample: rootRow("Error"), meaning: "Project stopped syncing: an error or a missing folder" },
  { sample: fileDot("bg-status-synced"), meaning: "File synced" },
  { sample: fileDot("bg-status-pending"), meaning: "Pending: a change waiting for the next sync" },
  { sample: fileDot("bg-status-conflict"), meaning: `File changed on two ${computers()}: a conflict` },
  {
    sample: icon(Link),
    meaning: `A project from ${anotherComputer()}, not on this one yet: link it to a local folder`,
  },
];

const MARKS: LegendRow[] = [
  {
    sample: (
      <span className="flex items-center gap-1.5">
        <span className={cn("text-sm", sensitiveNameClass("secret"))}>.env.local</span>
        <SensitivityMark sensitivity="secret" />
      </span>
    ),
    meaning: "Secret: a sensitive file that may contain secrets",
  },
  {
    sample: <SensitivityMark sensitivity="tokenHint" />,
    meaning: "May contain API tokens",
  },
  {
    sample: (
      <Badge variant="secondary" className="font-normal">
        Encrypted
      </Badge>
    ),
    meaning: "Encrypted before it reaches the cloud folder",
  },
  {
    sample: (
      <Badge variant="outline" className="font-normal">
        Waiting for unlock
      </Badge>
    ),
    meaning: "Held: syncs once you unlock encrypted files",
  },
  {
    sample: size(80 * MB, "danger"),
    meaning: "Too large: over the size limit and not synced",
  },
  { sample: size(30 * MB, "warning"), meaning: "Close to the size limit" },
  { sample: size(6 * MB, "heavy"), meaning: "A large file" },
  {
    sample: (
      <span className="font-mono text-xs text-foreground">{DEMO_CONFLICTS[0]?.sibling}</span>
    ),
    meaning: `Conflict sibling: the other ${computer()}'s version, saved next to the file`,
  },
  {
    sample: (
      <span className="block w-40">
        <SidebarItem
          label="Conflicts"
          conflictCount={1}
          leading={icon(TriangleAlert, "text-status-conflict")}
          onClick={noop}
        />
      </span>
    ),
    meaning: "Conflicts across all projects, with their count",
  },
  {
    sample: (
      <span className="block w-40">
        <SidebarItem
          label="Errors"
          count={2}
          leading={icon(CircleAlert, "text-status-error")}
          onClick={noop}
        />
      </span>
    ),
    meaning: "Errors that need you, with their count",
  },
  {
    sample: (
      <span className={buttonVariants({ variant: "secondary", size: "xs" })}>
        <Download aria-hidden />
        Update
      </span>
    ),
    meaning: "A new version of Dotlore is ready to install",
  },
];

const ICONS: LegendRow[] = [
  { sample: icon(Search), meaning: "Search projects" },
  { sample: icon(Plus), meaning: "Add a project or agent; add files to track" },
  { sample: icon(RefreshCw), meaning: "Sync now; refresh agents" },
  { sample: icon(Eye), meaning: "Hide unlinked projects" },
  { sample: icon(EyeOff), meaning: "Show unlinked projects" },
  { sample: icon(LayoutGrid), meaning: "All projects" },
  { sample: icon(Star), meaning: "Starred projects; star or unstar a project" },
  { sample: icon(CircleAlert, "text-status-error"), meaning: "Errors" },
  { sample: icon(TriangleAlert, "text-status-conflict"), meaning: "Conflicts" },
  { sample: icon(KeyRound), meaning: "Sensitive files; show only sensitive files" },
  { sample: icon(Trash2), meaning: "Trash; remove from Dotlore; delete from the trash" },
  { sample: icon(ArchiveRestore), meaning: "Restore from the trash" },
  { sample: icon(Info), meaning: "A note about this page" },
  { sample: icon(EllipsisVertical), meaning: "More actions" },
  { sample: icon(Check), meaning: "The option in use, in a menu" },
  { sample: icon(WrapText), meaning: "Word wrap" },
  { sample: icon(FolderOpen), meaning: "Go to cloud folder; go to location" },
  { sample: icon(History), meaning: "File history" },
  { sample: icon(ChevronUp), meaning: "Previous change" },
  { sample: icon(ChevronDown), meaning: "Next change" },
  { sample: icon(CircleHelp), meaning: "What is a sibling file?" },
  { sample: icon(Maximize2), meaning: "Expand to full window" },
  { sample: icon(Minimize2), meaning: "Exit full window" },
  { sample: icon(Download), meaning: "Update Dotlore" },
  { sample: icon(ScrollText), meaning: "View changelog" },
  { sample: icon(Sun), meaning: "Switch to dark theme" },
  { sample: icon(Moon), meaning: "Switch to light theme" },
  { sample: icon(Settings), meaning: "Settings" },
];

export const LEGEND_SECTIONS: { title: string; rows: LegendRow[] }[] = [
  { title: "Sync state", rows: SYNC_STATE },
  { title: "Marks and badges", rows: MARKS },
  { title: "Buttons", rows: ICONS },
];

/** Every icon and status mark the window shows, each beside its meaning. */
export function IconLegend() {
  return (
    <div className="flex flex-col gap-4">
      {LEGEND_SECTIONS.map((section) => (
        <section key={section.title} className="flex flex-col gap-1.5">
          <h3 className="text-xs font-medium text-muted-foreground">{section.title}</h3>
          <ul className="flex flex-col gap-1">
            {section.rows.map((row) => (
              <li key={row.meaning} className="flex min-h-7 items-center gap-3">
                {/* A sample, not a control: no focus, no clicks, no tooltip. */}
                <span inert className="flex w-44 shrink-0 items-center justify-center">
                  {row.sample}
                </span>
                <span className="text-sm text-foreground">{row.meaning}</span>
              </li>
            ))}
          </ul>
        </section>
      ))}
    </div>
  );
}
