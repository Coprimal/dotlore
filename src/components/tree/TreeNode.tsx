import { memo, useRef, useState } from "react";

import { revealItemInDir } from "@tauri-apps/plugin-opener";
import { ChevronDown, ChevronRight } from "lucide-react";

import {
  ContextMenu,
  ContextMenuContent,
  ContextMenuItem,
  ContextMenuSeparator,
  ContextMenuTrigger,
} from "@/components/ui/context-menu";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import type { KeepAllChoice } from "@/lib/conflicts";
import { composeLivePath } from "@/lib/path";
import type { FileStatus, NodeWeight, TreeNode as TreeNodeData } from "@/lib/tree";
import { nodeStatus, nodeWeight } from "@/lib/tree";
import type { ConflictView, EntryView, Sensitivity } from "@/lib/types";
import { cn } from "@/lib/utils";

import { coveringEntry, formatBytes, untrackTarget } from "./entries";
import { KeepAllMenuItems } from "./KeepAllMenuItems";
import { quickResolveItems } from "./quick-resolve";
import { SensitivityMark, sensitiveNameClass, sensitivityLabel } from "./SensitivityMark";
import { tabPathWithin } from "./tree-keys";

export type TreeKeepScope = {
  kind: "file" | "folder";
  path: string;
};

/** Left inset shared by every row. */
const TREE_INSET = "10px";
/**
 * One level: the `size-4` chevron plus the `gap-1.5` before the folder label.
 * A child then starts where its parent's name starts.
 */
const TREE_LEVEL = "calc(1rem + 0.375rem)";

export function weightClass(weight: NodeWeight): string {
  switch (weight) {
    case "ok":
      return "text-muted-foreground";
    case "notice":
      return "text-foreground";
    case "heavy":
      return "text-size-heavy";
    case "warning":
      return "text-size-warning";
    case "danger":
      return "text-destructive";
  }
}

function statusDotClass(status: FileStatus): string {
  switch (status) {
    case "synced":
      return "bg-status-synced";
    case "conflict":
      return "bg-status-conflict";
    case "pending":
      return "bg-status-pending";
  }
}

function statusLabel(status: FileStatus): string {
  switch (status) {
    case "synced":
      return "Synced";
    case "conflict":
      return "Conflict";
    case "pending":
      return "Waiting to sync";
  }
}

type TreeNodeProps = {
  node: TreeNodeData;
  depth: number;
  selectedRel: string | null;
  conflictSet: Set<string>;
  isOpen: (path: string, depth: number) => boolean;
  onToggle: (path: string, depth: number) => void;
  onSelect: (path: string) => void;
  entries: EntryView[];
  onUntrack: (entry: EntryView) => void;
  rootPath: string;
  maxFileBytes: number;
  sensitivityByRel: ReadonlyMap<string, Sensitivity | null>;
  scopedViews?: (path: string, kind: "file" | "folder") => ConflictView[];
  onQuickResolve?: (
    scope: TreeKeepScope,
    choice: KeepAllChoice,
    device?: string,
  ) => void;
  quickResolveDisabled?: boolean;
  onMarkSensitive?: (rel: string) => void;
  /** Removes the pattern "Mark as sensitive" added; offered for `unmarkableRels` only. */
  onUnmarkSensitive?: (rel: string) => void;
  /** Candidates (the Mark line is listed); `checkUnmark` decides when the menu opens. */
  unmarkableRels?: ReadonlySet<string>;
  /** Asks the backend whether Unmark applies to a candidate; false on any doubt. */
  checkUnmark?: (rel: string) => Promise<boolean>;
  /** Disables both Mark and Unmark (Dotlore is locked). */
  markSensitiveDisabled?: boolean;
  onHistory?: (rel: string) => void;
  /**
   * The tree's tab stop when it is this row or below it, else null, so a
   * key press re-renders only the rows on that branch (see `tabPathWithin`).
   */
  tabPath?: string | null;
};

/**
 * Memoized: a status push re-renders `FileTree`, and a row whose props did
 * not change skips it. Named apart so its own children use the memoized
 * `TreeNode`.
 */
export const TreeNode = memo(function TreeNodeRow({
  node,
  depth,
  selectedRel,
  conflictSet,
  isOpen,
  onToggle,
  onSelect,
  entries,
  onUntrack,
  rootPath,
  maxFileBytes,
  sensitivityByRel,
  scopedViews,
  onQuickResolve,
  quickResolveDisabled,
  onMarkSensitive,
  onUnmarkSensitive,
  unmarkableRels,
  checkUnmark,
  markSensitiveDisabled,
  onHistory,
  tabPath = null,
}: TreeNodeProps) {
  // The Unmark check runs when this row's menu opens, never per render: null
  // while it runs (the item shows "Checking…"), then the backend's answer.
  const [unmarkAllowed, setUnmarkAllowed] = useState<boolean | null>(null);
  const unmarkRequest = useRef(0);
  const unmarkCandidate =
    !!onUnmarkSensitive &&
    !!checkUnmark &&
    node.kind === "file" &&
    !!unmarkableRels?.has(node.path);

  function onMenuOpenChange(menuOpen: boolean) {
    if (!menuOpen || !unmarkCandidate || !checkUnmark) return;
    const request = ++unmarkRequest.current;
    setUnmarkAllowed(null);
    void checkUnmark(node.path)
      .catch(() => false)
      .then((allowed) => {
        if (request === unmarkRequest.current) setUnmarkAllowed(allowed);
      });
  }

  const status = nodeStatus(node, conflictSet);
  const weight = nodeWeight(node, maxFileBytes);
  const selected = node.kind === "file" && selectedRel === node.path;
  const open = node.kind === "folder" && isOpen(node.path, depth);
  const expandable = node.kind === "folder" && node.children.length > 0;
  const covering = coveringEntry(node.path, entries);
  // The name's own title hides the row's "Covered by" title, so it keeps it.
  const nameTitle = covering ? `${node.path} (covered by ${covering.key})` : node.path;
  const target = untrackTarget(node.path, node.kind, entries);
  const overLimit =
    node.kind === "file" && weight === "danger"
      ? "Exceeds the size limit and is not being synced"
      : undefined;
  const views = scopedViews?.(node.path, node.kind) ?? [];
  const menu = onQuickResolve && views.length > 0 ? quickResolveItems(views) : null;

  function choose(choice: KeepAllChoice, device?: string) {
    onQuickResolve?.({ kind: node.kind, path: node.path }, choice, device);
  }

  const sensitivity = node.kind === "file" ? sensitivityByRel.get(node.path) : null;
  // Its own name, so the chevron's "Collapse …" label is not read with it. It
  // carries everything the row shows: size, limit and covering entry too.
  const rowLabel = [
    node.name,
    sensitivityLabel(sensitivity),
    formatBytes(node.bytes),
    overLimit,
    covering ? `covered by ${covering.key}` : null,
    statusLabel(status),
  ]
    .filter(Boolean)
    .join(", ");

  return (
    <>
      <ContextMenu onOpenChange={onMenuOpenChange}>
        <ContextMenuTrigger
          render={
            <div
              role="treeitem"
              data-tree-path={node.path}
              aria-label={rowLabel}
              tabIndex={tabPath === node.path ? 0 : -1}
              aria-level={depth + 1}
              aria-expanded={expandable ? open : undefined}
              aria-current={selected ? "true" : undefined}
              className={cn(
                "group relative flex h-8 w-full items-center gap-2 rounded-2xl pr-2 outline-none",
                "transition-colors duration-[var(--dur-short)] ease-[var(--ease-out)]",
                "hover:bg-muted/70 focus-visible:ring-[3px] focus-visible:ring-ring/50",
                selected && "bg-muted",
              )}
              style={{ paddingLeft: TREE_INSET }}
              title={covering ? `Covered by ${covering.key}` : undefined}
            />
          }
        >
          {expandable ? (
            <button
              type="button"
              tabIndex={-1}
              aria-expanded={open}
              aria-label={open ? `Collapse ${node.name}` : `Expand ${node.name}`}
              onClick={() => onToggle(node.path, depth)}
              className="flex min-w-0 flex-1 items-center gap-1.5 text-left text-foreground"
            >
              {open ? (
                <ChevronDown aria-hidden className="size-4 shrink-0 text-muted-foreground" />
              ) : (
                <ChevronRight aria-hidden className="size-4 shrink-0 text-muted-foreground" />
              )}
              <span className="min-w-0 truncate text-sm" title={nameTitle}>
                {node.name}
              </span>
            </button>
          ) : node.kind === "folder" ? (
            <span className="flex min-w-0 flex-1 items-center gap-1.5 text-foreground">
              <span aria-hidden className="size-4 shrink-0" />
              <span className="min-w-0 truncate text-sm" title={nameTitle}>
                {node.name}
              </span>
            </span>
          ) : (
            <button
              type="button"
              tabIndex={-1}
              onClick={() => onSelect(node.path)}
              title={nameTitle}
              className="flex min-w-0 flex-1 items-center text-left text-foreground"
            >
              <span
                className={cn("min-w-0 truncate text-sm", sensitiveNameClass(sensitivity))}
              >
                {node.name}
              </span>
            </button>
          )}
          <SensitivityMark sensitivity={sensitivity} />
          <span
            className={cn(
              "ml-auto shrink-0 text-right tabular-nums text-xs",
              weightClass(weight),
            )}
            title={overLimit}
          >
            {formatBytes(node.bytes)}
          </span>
          <StatusMark status={status} />
        </ContextMenuTrigger>
        <ContextMenuContent className="min-w-40">
          <ContextMenuItem
            onClick={() => {
              void revealItemInDir(composeLivePath(rootPath, node.path)).catch(() => {
                // Path missing or the file manager is unavailable.
              });
            }}
          >
            Go to location
          </ContextMenuItem>
          {onHistory && node.kind === "file" ? (
            <ContextMenuItem onClick={() => onHistory(node.path)}>History…</ContextMenuItem>
          ) : null}
          {onMarkSensitive && node.kind === "file" && sensitivity !== "secret" ? (
            <ContextMenuItem
              disabled={markSensitiveDisabled ?? false}
              onClick={() => onMarkSensitive(node.path)}
            >
              Mark as sensitive
            </ContextMenuItem>
          ) : null}
          {onUnmarkSensitive && unmarkCandidate && unmarkAllowed !== false ? (
            <ContextMenuItem
              disabled={unmarkAllowed === null || (markSensitiveDisabled ?? false)}
              onClick={() => onUnmarkSensitive(node.path)}
            >
              {unmarkAllowed === null ? "Checking…" : "Unmark as sensitive"}
            </ContextMenuItem>
          ) : null}
          {target ? (
            <>
              <ContextMenuSeparator />
              <ContextMenuItem variant="destructive" onClick={() => onUntrack(target)}>
                Untrack
              </ContextMenuItem>
            </>
          ) : null}
          {menu ? (
            <>
              <ContextMenuSeparator />
              <KeepAllMenuItems
                menu={menu}
                disabled={quickResolveDisabled ?? false}
                onChoose={choose}
              />
            </>
          ) : null}
        </ContextMenuContent>
      </ContextMenu>
      {open ? (
        <div
          role="group"
          className="relative flex w-full flex-col gap-0.5"
          style={{ paddingLeft: TREE_LEVEL }}
        >
          <span
            aria-hidden
            className="pointer-events-none absolute -top-0.5 bottom-0 z-10 w-[0.5px] -translate-x-1/2 bg-foreground/15"
            style={{ left: `calc(${TREE_INSET} + 0.5rem)` }}
          />
          {node.children.map((child) => (
            <TreeNode
              key={child.path}
              node={child}
              depth={depth + 1}
              selectedRel={selectedRel}
              conflictSet={conflictSet}
              isOpen={isOpen}
              onToggle={onToggle}
              onSelect={onSelect}
              entries={entries}
              onUntrack={onUntrack}
              rootPath={rootPath}
              maxFileBytes={maxFileBytes}
              sensitivityByRel={sensitivityByRel}
              scopedViews={scopedViews}
              onQuickResolve={onQuickResolve}
              quickResolveDisabled={quickResolveDisabled}
              onMarkSensitive={onMarkSensitive}
              onUnmarkSensitive={onUnmarkSensitive}
              unmarkableRels={unmarkableRels}
              checkUnmark={checkUnmark}
              markSensitiveDisabled={markSensitiveDisabled}
              onHistory={onHistory}
              tabPath={tabPathWithin(tabPath, child.path)}
            />
          ))}
        </div>
      ) : null}
    </>
  );
});

/** The dot with its text, so the status is not told by colour alone. */
function StatusMark({ status }: { status: FileStatus }) {
  const label = statusLabel(status);
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          // Empty title: the row's native "Covered by" title does not show over the tooltip.
          <span
            role="img"
            className="flex w-4 shrink-0 items-center justify-center"
            aria-label={label}
            title=""
          />
        }
      >
        <span
          aria-hidden
          className={cn("size-2 rounded-full", statusDotClass(status))}
        />
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  );
}
