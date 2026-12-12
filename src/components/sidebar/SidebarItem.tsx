import { Link, Loader2, Pin, Star } from "lucide-react";
import type { ReactNode } from "react";

import { KeepAllMenuItems } from "@/components/tree/KeepAllMenuItems";
import { quickResolveItems } from "@/components/tree/quick-resolve";
import { Badge } from "@/components/ui/badge";
import {
  ContextMenu,
  ContextMenuContent,
  ContextMenuItem,
  ContextMenuSeparator,
  ContextMenuTrigger,
} from "@/components/ui/context-menu";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import type { KeepAllChoice } from "@/lib/conflicts";
import type { ConflictView, RootStatus } from "@/lib/types";
import { cn } from "@/lib/utils";
import { thisComputer } from "@/lib/os";

function statusDotClass(kind: RootStatus["kind"]): string {
  switch (kind) {
    case "Synced":
      return "bg-status-synced";
    case "Conflicts":
      return "bg-status-conflict";
    case "Checking":
    case "Pending":
    case "Retrying":
      return "bg-status-pending";
    case "RootMissing":
    case "GitMissing":
    case "Error":
      return "bg-status-error";
  }
}

const LINK_LABEL = "Link to a local folder";

type SidebarItemProps = {
  id?: string;
  label: string;
  title?: string;
  selected?: boolean;
  statusKind?: RootStatus["kind"];
  /** Tooltip and accessible name of the status dot. */
  statusLabel?: string;
  /** The row's key in the sidebar's roving tabindex (see `Sidebar`). */
  rowKey?: string;
  /** This row is the sidebar's one Tab stop. */
  tabbable?: boolean;
  leading?: ReactNode;
  conflictCount?: number;
  /** A plain count badge, for nav rows. */
  count?: number;
  /** Tooltip and accessible name for the count badge. */
  countLabel?: string;
  /** Show the count badge at 0 too. */
  showZero?: boolean;
  starred?: boolean;
  /** Pinned to the top of its section. */
  pinned?: boolean;
  linked?: boolean;
  /** A link to a local folder is in progress for this row. */
  linking?: boolean;
  onClick: () => void;
  onConflictClick?: () => void;
  onToggleStar?: () => void;
  onTogglePin?: () => void;
  onLink?: () => void;
  /** Open the rename dialog for this row. */
  onRename?: () => void;
  onRemove?: () => void;
  /** Stop syncing on this Mac; the project stays on Dotlore as an unlinked row. */
  onUnlink?: () => void;
  onReveal?: () => void;
  onRecover?: () => void;
  /** Conflict model for the keep section. `"loading"` is a disabled placeholder. */
  keepAll?: { views: ConflictView[] } | "loading";
  onKeepAll?: (choice: KeepAllChoice) => void;
  keepAllDisabled?: boolean;
  /** Fired when the row context menu opens or closes. */
  onMenuOpenChange?: (open: boolean) => void;
  writeDisabled?: boolean;
  /** Nothing is tracked in this root; the label is shown at lower opacity. */
  dimmed?: boolean;
};

export function SidebarItem({
  id,
  label,
  title,
  selected = false,
  statusKind,
  statusLabel,
  rowKey,
  tabbable = false,
  leading,
  conflictCount = 0,
  count = 0,
  countLabel,
  showZero = false,
  starred = false,
  pinned = false,
  linked,
  linking = false,
  onClick,
  onConflictClick,
  onToggleStar,
  onTogglePin,
  onLink,
  onRename,
  onRemove,
  onUnlink,
  onReveal,
  onRecover,
  keepAll,
  onKeepAll,
  keepAllDisabled = false,
  onMenuOpenChange,
  writeDisabled = false,
  dimmed = false,
}: SidebarItemProps) {
  const conflictLabel = `${conflictCount} ${conflictCount === 1 ? "conflict" : "conflicts"}`;
  const row = (
    <div
      id={id}
      className={cn(
        "group relative flex h-8 w-full items-center gap-2 rounded-2xl px-2 mb-2",
        "transition-colors duration-[var(--dur-short)] ease-[var(--ease-out)]",
        "hover:bg-sidebar-accent/80",
        selected && "bg-sidebar-accent",
      )}
    >
      <button
        type="button"
        title={title}
        data-sidebar-row={rowKey}
        tabIndex={rowKey === undefined ? undefined : tabbable ? 0 : -1}
        aria-current={selected ? "true" : undefined}
        onClick={onClick}
        className={cn(
          "flex min-w-0 flex-1 items-center gap-2 text-left text-sidebar-foreground",
          dimmed && "opacity-50",
        )}
      >
        {statusKind ? (
          <StatusDot kind={statusKind} label={statusLabel ?? statusKind} />
        ) : (
          leading
        )}
        <span className="min-w-0 flex-1 truncate text-sm">{label}</span>
      </button>
      {conflictCount > 0 && (
        <Tooltip>
          <TooltipTrigger
            render={
              <button
                type="button"
                aria-label={conflictLabel}
                onClick={(event) => {
                  event.stopPropagation();
                  (onConflictClick ?? onClick)();
                }}
                className="shrink-0"
              />
            }
          >
            <Badge
              variant="secondary"
              className="h-5 min-w-5 px-1.5 text-xs tabular-nums"
            >
              {conflictCount}
            </Badge>
          </TooltipTrigger>
          <TooltipContent>{conflictLabel}</TooltipContent>
        </Tooltip>
      )}
      {(count > 0 || showZero) &&
        (countLabel ? (
          <Tooltip>
            <TooltipTrigger
              render={<span role="img" className="inline-flex shrink-0" aria-label={countLabel} />}
            >
              <Badge variant="secondary" className="h-5 min-w-5 px-1.5 text-xs tabular-nums">
                {count}
              </Badge>
            </TooltipTrigger>
            <TooltipContent>{countLabel}</TooltipContent>
          </Tooltip>
        ) : (
          <Badge variant="secondary" className="h-5 min-w-5 shrink-0 px-1.5 text-xs tabular-nums">
            {count}
          </Badge>
        ))}
      {pinned && onTogglePin && (
        <RowAction label="Unpin" pressed onClick={onTogglePin} className="text-foreground">
          <Pin aria-hidden className="size-3.5 fill-current" />
        </RowAction>
      )}
      {onToggleStar && (
        <HoverOnly visible={starred}>
          <RowAction
            label={starred ? "Unstar" : "Star"}
            pressed={starred}
            onClick={onToggleStar}
            className={starred ? "text-foreground" : undefined}
          >
            <Star
              aria-hidden
              className={cn("size-3.5", starred && "fill-current text-foreground")}
            />
          </RowAction>
        </HoverOnly>
      )}
      {linked === false && onLink && (
        <Tooltip>
          <TooltipTrigger
            render={
              <button
                type="button"
                aria-label={LINK_LABEL}
                aria-busy={linking || undefined}
                disabled={writeDisabled || linking}
                onClick={(event) => {
                  event.stopPropagation();
                  onLink();
                }}
                className="shrink-0 rounded-full p-0.5 text-muted-foreground hover:text-foreground"
              />
            }
          >
            {linking ? (
              <Loader2 aria-hidden className="size-3.5 animate-spin" />
            ) : (
              <Link aria-hidden className="size-3.5" />
            )}
          </TooltipTrigger>
          <TooltipContent>{LINK_LABEL}</TooltipContent>
        </Tooltip>
      )}
    </div>
  );

  if (
    !onMenuOpenChange &&
    keepAll === undefined &&
    !onTogglePin &&
    !onRename &&
    !onReveal &&
    !onUnlink &&
    !onRemove &&
    !onRecover
  ) {
    return row;
  }

  const keepMenu =
    keepAll !== undefined && keepAll !== "loading" && keepAll.views.length > 0
      ? quickResolveItems(keepAll.views)
      : null;
  const showKeep = keepAll === "loading" || keepMenu !== null;
  const showOther = Boolean(
    onTogglePin || onRename || onReveal || onUnlink || onRemove || onRecover,
  );

  return (
    <ContextMenu onOpenChange={onMenuOpenChange}>
      <ContextMenuTrigger render={<div className="w-full" />}>{row}</ContextMenuTrigger>
      <ContextMenuContent className="min-w-40">
        {keepAll === "loading" ? (
          <ContextMenuItem disabled>{`Keep all from ${thisComputer()}`}</ContextMenuItem>
        ) : keepMenu ? (
          <KeepAllMenuItems
            menu={keepMenu}
            disabled={keepAllDisabled}
            onChoose={(choice) => onKeepAll?.(choice)}
          />
        ) : null}
        {showKeep && showOther ? <ContextMenuSeparator /> : null}
        {onTogglePin ? (
          <ContextMenuItem onClick={onTogglePin}>{pinned ? "Unpin" : "Pin to top"}</ContextMenuItem>
        ) : null}
        {onRename ? (
          <ContextMenuItem disabled={writeDisabled} onClick={onRename}>
            Rename…
          </ContextMenuItem>
        ) : null}
        {onReveal ? (
          <ContextMenuItem onClick={onReveal}>Go to location</ContextMenuItem>
        ) : null}
        {onUnlink ? (
          <ContextMenuItem disabled={writeDisabled} onClick={onUnlink}>
            Unlink
          </ContextMenuItem>
        ) : null}
        {onRemove ? (
          <ContextMenuItem
            variant="destructive"
            disabled={writeDisabled}
            onClick={onRemove}
          >
            Remove
          </ContextMenuItem>
        ) : null}
        {onRecover ? (
          <ContextMenuItem disabled={writeDisabled} onClick={onRecover}>
            Recover
          </ContextMenuItem>
        ) : null}
      </ContextMenuContent>
    </ContextMenu>
  );
}

/** The dot with its text, so the status is not told by colour alone. */
function StatusDot({ kind, label }: { kind: RootStatus["kind"]; label: string }) {
  return (
    <Tooltip>
      <TooltipTrigger
        // Empty title: the row's native path title does not show over the tooltip.
        render={
          <span role="img" className="inline-flex shrink-0" aria-label={label} title="" />
        }
      >
        <span
          aria-hidden
          className={cn("size-2.5 shrink-0 rounded-full", statusDotClass(kind))}
        />
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  );
}

function HoverOnly({
  visible = false,
  children,
}: {
  visible?: boolean;
  children: ReactNode;
}) {
  return (
    <span
      className={cn(
        "inline-flex",
        !visible && "hidden group-hover:inline-flex group-focus-within:inline-flex",
      )}
    >
      {children}
    </span>
  );
}

function RowAction({
  label,
  pressed,
  disabled,
  onClick,
  className,
  children,
}: {
  label: string;
  pressed?: boolean;
  disabled?: boolean;
  onClick: () => void;
  className?: string;
  children: ReactNode;
}) {
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <button
            type="button"
            aria-label={label}
            aria-pressed={pressed}
            disabled={disabled}
            onClick={(event) => {
              event.stopPropagation();
              onClick();
            }}
            className={cn(
              "shrink-0 rounded-full p-0.5 text-muted-foreground hover:text-foreground disabled:opacity-50",
              className,
            )}
          />
        }
      >
        {children}
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  );
}
