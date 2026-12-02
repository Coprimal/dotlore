import { Info, KeyRound } from "lucide-react";

import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import type { Sensitivity } from "@/lib/types";

/** Purple color for a Secret file's name; nothing otherwise. */
export function sensitiveNameClass(
  sensitivity: Sensitivity | null | undefined,
): string | undefined {
  return sensitivity === "secret" ? "text-status-sensitive" : undefined;
}

/** The mark's text, or null for a plain file. */
export function sensitivityLabel(sensitivity: Sensitivity | null | undefined): string | null {
  return sensitivity === "secret"
    ? "Sensitive file — may contain secrets"
    : sensitivity === "tokenHint"
      ? "May contain API tokens"
      : null;
}

/** Key or hint icon with a tooltip; renders nothing for a plain file. */
export function SensitivityMark({
  sensitivity,
}: {
  sensitivity: Sensitivity | null | undefined;
}) {
  const label = sensitivityLabel(sensitivity);
  if (!label) return null;

  return (
    <Tooltip>
      <TooltipTrigger
        render={<span className="inline-flex shrink-0" aria-label={label} />}
      >
        {sensitivity === "secret" ? (
          <KeyRound aria-hidden className="size-3.5 text-status-sensitive" />
        ) : (
          <Info aria-hidden className="size-3.5 text-muted-foreground" />
        )}
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  );
}
