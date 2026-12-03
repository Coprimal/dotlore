import { revealItemInDir } from "@tauri-apps/plugin-opener";
import { EllipsisVertical, History as HistoryIcon, Star } from "lucide-react";
import { useState, type ReactNode } from "react";

import { RemoveRootAlert } from "@/components/sidebar/RemoveRootAlert";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { BLOCKED, removeRoot } from "@/lib/ipc";
import { useRoots } from "@/lib/roots";
import { cn } from "@/lib/utils";

import { ProjectIgnoreDialog } from "./ProjectIgnoreDialog";
import { RevealInFinderButton } from "./RevealInFinderButton";

function useSelectedRoot() {
  const {
    roots,
    selectedSlug,
    view,
    starredSlugs,
    toggleStar,
    showHistory,
    locked,
    seeding,
  } = useRoots();
  const root = roots.find((row) => row.slug === selectedSlug) ?? null;
  const active = view === "root" && root !== null;
  const starred = root !== null && starredSlugs.includes(root.slug);
  const seedingThis =
    selectedSlug !== null && seeding.some((item) => item.slug === selectedSlug);
  const revealPath = root?.path ? root.path : null;
  const removeDisabled = !active || locked || seedingThis;
  return {
    root,
    active,
    starred,
    revealPath,
    removeDisabled,
    toggleStar,
    showHistory,
  };
}

export function StarRootButton() {
  const { root, active, starred, toggleStar } = useSelectedRoot();

  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <Button
            type="button"
            variant="ghost"
            size="icon-xs"
            disabled={!active}
            aria-label={starred ? "Unstar" : "Star"}
            aria-pressed={starred}
            onClick={() => {
              if (root) toggleStar(root.slug);
            }}
            className={cn("text-muted-foreground", starred && "text-foreground")}
          />
        }
      >
        <Star aria-hidden className={cn(starred && "fill-current")} />
      </TooltipTrigger>
      <TooltipContent>{starred ? "Unstar" : "Star"}</TooltipContent>
    </Tooltip>
  );
}

function RemoveRootControl({
  children,
}: {
  children: (openRemove: () => void, disabled: boolean) => ReactNode;
}) {
  const { root, removeDisabled } = useSelectedRoot();
  const [removeOpen, setRemoveOpen] = useState(false);

  return (
    <>
      {children(() => setRemoveOpen(true), removeDisabled)}
      <RemoveRootAlert
        slug={root?.slug ?? null}
        name={root?.name ?? "this project"}
        open={removeOpen}
        onOpenChange={setRemoveOpen}
      />
    </>
  );
}

export function RootOverflowMenu() {
  const { root, active, revealPath, removeDisabled, showHistory } = useSelectedRoot();
  const { refreshRoots } = useRoots();
  const [menuOpen, setMenuOpen] = useState(false);
  const [ignoreOpen, setIgnoreOpen] = useState(false);
  const [unlinkOpen, setUnlinkOpen] = useState(false);
  const [unlinking, setUnlinking] = useState(false);
  const unlinkDisabled = removeDisabled || unlinking || !root?.linked;

  /** Held through the refresh: a second remove on the unlinked row would hide it. */
  async function unlink(slug: string) {
    if (unlinkDisabled) return;
    setUnlinking(true);
    try {
      if ((await removeRoot(slug)) === BLOCKED) return;
      await refreshRoots();
    } catch {
      // Banner is set by `runTask()`.
    } finally {
      setUnlinking(false);
    }
  }

  function reveal() {
    if (!revealPath) return;
    void revealItemInDir(revealPath).catch(() => {
      // Path missing or the file manager is unavailable.
    });
  }

  return (
    <RemoveRootControl>
      {(openRemove, removeDisabled) => (
        <>
          <DropdownMenu open={menuOpen} onOpenChange={setMenuOpen}>
            <Tooltip disabled={menuOpen}>
              <TooltipTrigger
                render={
                  <DropdownMenuTrigger
                    render={
                      <Button
                        type="button"
                        variant="ghost"
                        size="icon-xs"
                        disabled={!active}
                        aria-label="More"
                        className="text-muted-foreground"
                      />
                    }
                  />
                }
              >
                <EllipsisVertical aria-hidden />
              </TooltipTrigger>
              <TooltipContent>More</TooltipContent>
            </Tooltip>
            <DropdownMenuContent align="end" sideOffset={6}>
              <DropdownMenuItem disabled={unlinkDisabled} onClick={() => setUnlinkOpen(true)}>
                Unlink
              </DropdownMenuItem>
              <DropdownMenuItem
                variant="destructive"
                disabled={removeDisabled}
                onClick={openRemove}
              >
                Remove
              </DropdownMenuItem>
              <DropdownMenuItem
                disabled={!active}
                onClick={() => setIgnoreOpen(true)}
              >
                Ignore list…
              </DropdownMenuItem>
              <DropdownMenuItem disabled={!active || !revealPath} onClick={reveal}>
                Go to location
              </DropdownMenuItem>
              <DropdownMenuItem
                disabled={!active || !root?.linked}
                onClick={() => {
                  if (root) showHistory(root.slug);
                }}
              >
                Deleted files…
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
          <ProjectIgnoreDialog
            slug={root?.slug ?? null}
            name={root?.name ?? "this project"}
            open={ignoreOpen}
            onOpenChange={setIgnoreOpen}
          />
          <RemoveRootAlert
            variant="unlink"
            slug={root?.slug ?? null}
            name={root?.name ?? "this project"}
            open={unlinkOpen}
            onOpenChange={setUnlinkOpen}
            onUnlink={unlink}
          />
        </>
      )}
    </RemoveRootControl>
  );
}

/** Opens the History panel for the shown file, as the tree's context menu does. */
function FileHistoryButton({ slug, rel }: { slug: string; rel: string }) {
  const { roots, showHistory } = useRoots();
  const linked = roots.some((row) => row.slug === slug && row.linked);

  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <Button
            type="button"
            variant="ghost"
            size="icon-xs"
            disabled={!linked}
            aria-label="History"
            onClick={() => showHistory(slug, rel)}
            className="text-muted-foreground"
          />
        }
      >
        <HistoryIcon aria-hidden />
      </TooltipTrigger>
      <TooltipContent>History</TooltipContent>
    </Tooltip>
  );
}

/** File panel header: reveal the file, its history, then the project star. */
export function FileHeaderActions({
  path,
  slug,
  rel,
}: {
  path: string | null;
  slug: string;
  rel: string;
}) {
  return (
    <div className="flex shrink-0 items-center gap-0.5">
      <RevealInFinderButton path={path} />
      <FileHistoryButton slug={slug} rel={rel} />
      <StarRootButton />
    </div>
  );
}
