import { revealItemInDir } from "@tauri-apps/plugin-opener";
import { useState, type ReactNode } from "react";

import { Row } from "@/components/trash/TrashTree";
import { SensitivityMark, sensitiveNameClass } from "@/components/tree/SensitivityMark";
import { Badge } from "@/components/ui/badge";
import {
  ContextMenu,
  ContextMenuContent,
  ContextMenuItem,
  ContextMenuSeparator,
  ContextMenuTrigger,
} from "@/components/ui/context-menu";
import { composeLivePath } from "@/lib/path";
import { buildTree, type TreeNode } from "@/lib/tree";
import { cn } from "@/lib/utils";

import type { SensitiveProject } from "./sensitive-files";

export type SensitiveSelection = { slug: string; rel: string };

type SensitiveTreeProps = {
  projects: SensitiveProject[];
  /** Encryption is on: every file gets the "Encrypted" badge. */
  encrypted: boolean;
  selection: SensitiveSelection | null;
  onSelect: (selection: SensitiveSelection) => void;
  /** `false` hides Untrack for that file. */
  canUntrack: (slug: string, rel: string) => boolean;
  untrackDisabled: boolean;
  onUntrack: (slug: string, rel: string) => void;
};

export function SensitiveTree({
  projects,
  encrypted,
  selection,
  onSelect,
  canUntrack,
  untrackDisabled,
  onUntrack,
}: SensitiveTreeProps) {
  /** Everything starts open; this holds the rows the user folded. */
  const [collapsed, setCollapsed] = useState<ReadonlySet<string>>(new Set());

  function toggle(key: string) {
    setCollapsed((current) => {
      const next = new Set(current);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  }

  function renderNodes(nodes: TreeNode[], project: SensitiveProject, depth: number): ReactNode {
    return nodes.map((node) => {
      if (node.kind === "file") {
        const selected = selection?.slug === project.slug && selection.rel === node.path;
        const held = project.files.some(
          (file) => file.rel === node.path && file.state === "Held",
        );
        return (
          <li key={node.path}>
            <ContextMenu>
              <ContextMenuTrigger render={<div className="w-full" />}>
                <Row
                  depth={depth}
                  selected={selected}
                  onClick={() => onSelect({ slug: project.slug, rel: node.path })}
                >
                  <span className={cn("whitespace-nowrap text-sm", sensitiveNameClass("secret"))}>
                    {node.name}
                  </span>
                  <SensitivityMark sensitivity="secret" />
                  {encrypted ? (
                    <Badge variant="secondary" className="shrink-0 font-normal">
                      Encrypted
                    </Badge>
                  ) : null}
                  {held ? (
                    <Badge variant="outline" className="shrink-0 font-normal">
                      Waiting for unlock
                    </Badge>
                  ) : null}
                </Row>
              </ContextMenuTrigger>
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
                {canUntrack(project.slug, node.path) ? (
                  <>
                    <ContextMenuSeparator />
                    <ContextMenuItem
                      variant="destructive"
                      disabled={untrackDisabled}
                      onClick={() => onUntrack(project.slug, node.path)}
                    >
                      Untrack
                    </ContextMenuItem>
                  </>
                ) : null}
              </ContextMenuContent>
            </ContextMenu>
          </li>
        );
      }
      const key = `f:${project.slug}/${node.path}`;
      const open = !collapsed.has(key);
      return (
        <li key={node.path}>
          <Row depth={depth} expanded={open} onClick={() => toggle(key)}>
            <span className="whitespace-nowrap text-sm">{node.name}</span>
          </Row>
          {open ? (
            <ul className="flex flex-col gap-0.5">
              {renderNodes(node.children, project, depth + 1)}
            </ul>
          ) : null}
        </li>
      );
    });
  }

  return (
    <ul className="flex w-max min-w-full flex-col gap-0.5">
      {projects.map((project) => {
        const key = `p:${project.slug}`;
        const open = !collapsed.has(key);
        return (
          <li key={project.slug}>
            <Row depth={0} expanded={open} onClick={() => toggle(key)}>
              <span className="whitespace-nowrap text-sm font-medium">{project.displayName}</span>
              <span className="shrink-0 tabular-nums text-xs text-muted-foreground">
                {project.files.length}
              </span>
            </Row>
            {open ? (
              <ul className="flex flex-col gap-0.5">
                {renderNodes(buildTree(project.files), project, 1)}
              </ul>
            ) : null}
          </li>
        );
      })}
    </ul>
  );
}
