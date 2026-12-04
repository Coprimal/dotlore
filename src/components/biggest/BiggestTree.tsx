import { revealItemInDir } from "@tauri-apps/plugin-opener";
import { useState, type ReactNode } from "react";

import { Row } from "@/components/trash/TrashTree";
import { formatBytes } from "@/components/tree/entries";
import { weightClass } from "@/components/tree/TreeNode";
import { Badge } from "@/components/ui/badge";
import {
  ContextMenu,
  ContextMenuContent,
  ContextMenuItem,
  ContextMenuSeparator,
  ContextMenuTrigger,
} from "@/components/ui/context-menu";
import { composeLivePath } from "@/lib/path";
import { bytesWeight, type TreeKind, type TreeNode } from "@/lib/tree";
import { cn } from "@/lib/utils";

import { BIGGEST_LIMIT, capNodes, type BiggestProject } from "./biggest-files";

export type BiggestSelection = { slug: string; rel: string };

type BiggestTreeProps = {
  projects: BiggestProject[];
  maxFileBytes: number;
  selection: BiggestSelection | null;
  onSelect: (selection: BiggestSelection) => void;
  onOpenProject: (slug: string) => void;
  /** `false` hides Untrack for that path. */
  canUntrack: (slug: string, rel: string, kind: TreeKind) => boolean;
  untrackDisabled: boolean;
  onUntrack: (slug: string, rel: string, kind: TreeKind) => void;
};

function Size({ bytes, className }: { bytes: number; className?: string }) {
  return (
    <span className={cn("ml-auto shrink-0 pl-4 text-right tabular-nums text-xs", className)}>
      {formatBytes(bytes)}
    </span>
  );
}

export function BiggestTree({
  projects,
  maxFileBytes,
  selection,
  onSelect,
  onOpenProject,
  canUntrack,
  untrackDisabled,
  onUntrack,
}: BiggestTreeProps) {
  /** Projects start open and folders closed; this holds the rows the user flipped. */
  const [flipped, setFlipped] = useState<ReadonlySet<string>>(new Set());

  function toggle(key: string) {
    setFlipped((current) => {
      const next = new Set(current);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  }

  function pathMenu(project: BiggestProject, node: TreeNode): ReactNode {
    return (
      <ContextMenuContent className="min-w-40">
        <ContextMenuItem
          onClick={() => {
            void revealItemInDir(composeLivePath(project.root, node.path)).catch(() => {
              // Path missing or the file manager is unavailable.
            });
          }}
        >
          Go to location
        </ContextMenuItem>
        {canUntrack(project.slug, node.path, node.kind) ? (
          <>
            <ContextMenuSeparator />
            <ContextMenuItem
              variant="destructive"
              disabled={untrackDisabled}
              onClick={() => onUntrack(project.slug, node.path, node.kind)}
            >
              Untrack
            </ContextMenuItem>
          </>
        ) : null}
      </ContextMenuContent>
    );
  }

  function renderNodes(nodes: TreeNode[], project: BiggestProject, depth: number): ReactNode {
    const { shown, hidden, hiddenBytes } = capNodes(nodes, BIGGEST_LIMIT);
    return (
      <>
        {shown.map((node) => {
          if (node.kind === "file") {
            const selected = selection?.slug === project.slug && selection.rel === node.path;
            return (
              <li key={node.path}>
                <ContextMenu>
                  <ContextMenuTrigger render={<div className="w-full" />}>
                    <Row
                      depth={depth}
                      selected={selected}
                      onClick={() => onSelect({ slug: project.slug, rel: node.path })}
                    >
                      <span className="min-w-0 truncate text-sm" title={node.path}>
                      {node.name}
                    </span>
                      {node.state === "TooLarge" ? (
                        <Badge variant="destructive" className="shrink-0 font-normal">
                          Too large to sync
                        </Badge>
                      ) : null}
                      {node.state === "Held" ? (
                        <Badge variant="outline" className="shrink-0 font-normal">
                          Waiting for unlock
                        </Badge>
                      ) : null}
                      <Size
                        bytes={node.bytes}
                        className={weightClass(
                          node.state === "TooLarge"
                            ? "danger"
                            : bytesWeight(node.bytes, maxFileBytes),
                        )}
                      />
                    </Row>
                  </ContextMenuTrigger>
                  {pathMenu(project, node)}
                </ContextMenu>
              </li>
            );
          }
          const key = `f:${project.slug}/${node.path}`;
          const open = flipped.has(key);
          return (
            <li key={node.path}>
              <ContextMenu>
                <ContextMenuTrigger render={<div className="w-full" />}>
                  <Row depth={depth} expanded={open} onClick={() => toggle(key)}>
                    <span className="min-w-0 truncate text-sm" title={node.path}>
                      {node.name}
                    </span>
                    <Size bytes={node.bytes} className="text-muted-foreground" />
                  </Row>
                </ContextMenuTrigger>
                {pathMenu(project, node)}
              </ContextMenu>
              {open ? (
                <ul className="flex flex-col gap-0.5">
                  {renderNodes(node.children, project, depth + 1)}
                </ul>
              ) : null}
            </li>
          );
        })}
        {hidden > 0 ? (
          <li
            className="flex h-8 items-center gap-1.5 pr-2"
            style={{ paddingLeft: `calc(10px + ${depth} * (1rem + 0.375rem) + 1rem + 0.375rem)` }}
          >
            <span className="min-w-0 truncate text-xs text-muted-foreground">
              {hidden} smaller {hidden === 1 ? "item" : "items"}
            </span>
            <Size bytes={hiddenBytes} className="text-muted-foreground" />
          </li>
        ) : null}
      </>
    );
  }

  return (
    <ul className="flex w-full flex-col gap-0.5">
      {projects.map((project) => {
        const key = `p:${project.slug}`;
        const open = !flipped.has(key);
        return (
          <li key={project.slug}>
            <ContextMenu>
              <ContextMenuTrigger render={<div className="w-full" />}>
                <Row depth={0} expanded={open} onClick={() => toggle(key)}>
                  <span className="min-w-0 truncate text-sm font-medium">
                    {project.displayName}
                  </span>
                  <Size bytes={project.bytes} className="text-foreground" />
                </Row>
              </ContextMenuTrigger>
              <ContextMenuContent className="min-w-40">
                <ContextMenuItem onClick={() => onOpenProject(project.slug)}>
                  Open project
                </ContextMenuItem>
              </ContextMenuContent>
            </ContextMenu>
            {open ? (
              <ul className="flex flex-col gap-0.5">
                {renderNodes(project.tree, project, 1)}
              </ul>
            ) : null}
          </li>
        );
      })}
    </ul>
  );
}
