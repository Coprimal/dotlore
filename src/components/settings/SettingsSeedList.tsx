import { Lock, X } from "lucide-react";
import { useState, type ReactNode } from "react";

import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { compareAlpha } from "@/lib/order";

const FIXED_LABEL = "Built in: always sensitive";
const FIXED_EXCEPTION_LABEL = "Built in exception: not sensitive unless a custom line matches";

function fixedLabel(line: string): string {
  return line.startsWith("!") ? FIXED_EXCEPTION_LABEL : FIXED_LABEL;
}

export function SettingsSeedList({
  id,
  label,
  hint,
  lines,
  fixedLines = [],
  disabled,
  catalog,
  action,
  onCommit,
  addPlaceholder,
}: {
  id: string;
  label?: string;
  hint: string;
  lines: string[];
  /** Lines always in effect: shown locked, never removable. */
  fixedLines?: string[];
  disabled: boolean;
  catalog?: ReactNode;
  action?: ReactNode;
  onCommit: (lines: string[]) => void;
  addPlaceholder: string;
}) {
  const [query, setQuery] = useState("");
  const [draft, setDraft] = useState("");
  const fixed = new Set(fixedLines);
  const shown = [...fixedLines, ...lines.filter((line) => !fixed.has(line))];
  const visible = shown
    .filter((line) => line.toLowerCase().includes(query.toLowerCase()))
    .sort(compareAlpha);

  function removeLine(line: string) {
    if (disabled) return;
    const index = lines.indexOf(line);
    if (index < 0) return;
    onCommit([...lines.slice(0, index), ...lines.slice(index + 1)]);
  }

  function commitAdd() {
    if (disabled) return;
    const trimmed = draft.trim();
    if (trimmed.length === 0) return;
    if (shown.includes(trimmed)) return;
    onCommit([...lines, trimmed]);
    setDraft("");
  }

  const list =
    shown.length === 0 ? (
      <p className="text-xs text-muted-foreground">No entries</p>
    ) : visible.length === 0 ? (
      <p className="text-xs text-muted-foreground">No matches</p>
    ) : (
      <div className="flex flex-col gap-1">
        {visible.map((line) => (
          <div
            key={line}
            className="flex items-center gap-2 rounded-2xl bg-muted/40 px-3 py-1.5 font-mono text-xs"
          >
            <span className="min-w-0 flex-1 truncate">{line}</span>
            {fixed.has(line) ? (
              <Tooltip>
                <TooltipTrigger
                  render={
                    <span
                      role="img"
                      tabIndex={0}
                      className="inline-flex size-6 shrink-0 items-center justify-center text-muted-foreground"
                      aria-label={fixedLabel(line)}
                    />
                  }
                >
                  <Lock aria-hidden className="size-3" />
                </TooltipTrigger>
                <TooltipContent>{fixedLabel(line)}</TooltipContent>
              </Tooltip>
            ) : (
              <Tooltip>
                <TooltipTrigger
                  render={
                    <Button
                      type="button"
                      variant="ghost"
                      size="icon-xs"
                      className="text-muted-foreground"
                      aria-label={`Remove ${line}`}
                      disabled={disabled}
                      onClick={() => removeLine(line)}
                    />
                  }
                >
                  <X aria-hidden />
                </TooltipTrigger>
                <TooltipContent>{`Remove ${line}`}</TooltipContent>
              </Tooltip>
            )}
          </div>
        ))}
      </div>
    );

  const toolbar = (
    <div
      data-slot="seed-list-toolbar"
      className="flex items-center gap-1.5"
    >
      {catalog}
      <Input
        placeholder="Search"
        value={query}
        disabled={disabled}
        className="h-8 min-w-0 flex-1 px-2.5 text-xs md:text-xs"
        onChange={(event) => setQuery(event.target.value)}
      />
      <Input
        id={id}
        placeholder={addPlaceholder}
        value={draft}
        disabled={disabled}
        spellCheck={false}
        className="h-8 min-w-0 flex-1 px-2.5 font-mono text-xs md:text-xs"
        onChange={(event) => setDraft(event.target.value)}
        onKeyDown={(event) => {
          if (event.key !== "Enter") return;
          event.preventDefault();
          commitAdd();
        }}
      />
      <Tooltip>
        <TooltipTrigger
          render={
            <Button
              type="button"
              variant="secondary"
              size="sm"
              className="shrink-0 text-xs"
              aria-label="Add"
              disabled={disabled}
              onClick={commitAdd}
            />
          }
        >
          Add
        </TooltipTrigger>
        <TooltipContent>Add</TooltipContent>
      </Tooltip>
      {action}
    </div>
  );

  return (
    <div className="flex min-h-0 flex-1 flex-col gap-1.5">
      {label ? (
        <label htmlFor={id} className="text-sm">
          {label}
        </label>
      ) : null}
      <div className="flex min-h-0 flex-1 flex-col gap-3">
        <div className="flex flex-col gap-1.5">
          {toolbar}
          <p className="text-xs text-muted-foreground">{hint}</p>
        </div>
        <div
          data-slot="seed-list-items"
          className="min-h-0 flex-1 overflow-y-auto"
        >
          {list}
        </div>
      </div>
    </div>
  );
}
