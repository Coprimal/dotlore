import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
  type ComponentProps,
  type ReactNode,
  type SyntheticEvent,
} from "react";
import { createPortal } from "react-dom";

import { Button } from "@/components/ui/button";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { isWindows } from "@/lib/os";
import { cn } from "@/lib/utils";

import { IconLegend } from "./IconLegend";
import { TOUR_STEPS, tourTarget, type TourPlacement, type TourStep } from "./tour-steps";

export type TourPosition = { index: number; count: number };

/** ←/→ move one step, clamped (a key never finishes); Esc ends; other keys do nothing. */
export function tourKey(state: TourPosition, key: string): TourPosition | "end" {
  const last = Math.max(0, state.count - 1);
  switch (key) {
    case "ArrowRight":
      return { ...state, index: Math.min(state.index + 1, last) };
    case "ArrowLeft":
      return { ...state, index: Math.max(state.index - 1, 0) };
    case "Escape":
      return "end";
    default:
      return state;
  }
}

type Box = { top: number; left: number; width: number; height: number };
type Size = { width: number; height: number };

/** Space kept clear around the target. */
const PAD = 6;
/** Gap between the cut-out and the card. */
const GAP = 10;
/** Closest the card comes to the window edge. */
const MARGIN = 12;
const CARD_WIDTH = 320;
const LEGEND_WIDTH = 560;

const OPPOSITE: Record<Exclude<TourPlacement, "center">, Exclude<TourPlacement, "center">> = {
  right: "left",
  left: "right",
  top: "bottom",
  bottom: "top",
};

const clamp = (value: number, min: number, max: number) =>
  Math.max(min, Math.min(value, Math.max(min, max)));

function centred(card: Size, view: Size): { top: number; left: number } {
  return {
    top: Math.max(MARGIN, (view.height - card.height) / 2),
    left: Math.max(MARGIN, (view.width - card.width) / 2),
  };
}

/**
 * The card beside the padded target, on `placement`'s side or flipped to
 * another side that fits; centred when there is no target or no side fits.
 */
export function placeCard(
  hole: Box | null,
  card: Size,
  view: Size,
  placement: TourPlacement,
): { top: number; left: number } {
  if (hole === null || placement === "center") return centred(card, view);
  const first = placement;
  const sides = [first, OPPOSITE[first], ...(["right", "left", "bottom", "top"] as const)];
  const midTop = clamp(hole.top + hole.height / 2 - card.height / 2, MARGIN, view.height - card.height - MARGIN);
  const midLeft = clamp(hole.left + hole.width / 2 - card.width / 2, MARGIN, view.width - card.width - MARGIN);
  for (const side of sides) {
    if (side === "right") {
      const left = hole.left + hole.width + GAP;
      if (left + card.width <= view.width - MARGIN) return { top: midTop, left };
    } else if (side === "left") {
      const left = hole.left - GAP - card.width;
      if (left >= MARGIN) return { top: midTop, left };
    } else if (side === "bottom") {
      const top = hole.top + hole.height + GAP;
      if (top + card.height <= view.height - MARGIN) return { top, left: midLeft };
    } else {
      const top = hole.top - GAP - card.height;
      if (top >= MARGIN) return { top, left: midLeft };
    }
  }
  return centred(card, view);
}

/** The padded box of a step's target, or `null` when it is missing or zero-sized. */
function measureHole(step: TourStep): Box | null {
  if (step.placement === "center") return null;
  const element = document.querySelector(tourTarget(step.id));
  if (!element) return null;
  const rect = element.getBoundingClientRect();
  if (rect.width === 0 || rect.height === 0) return null;
  return {
    top: rect.top - PAD,
    left: rect.left - PAD,
    width: rect.width + PAD * 2,
    height: rect.height + PAD * 2,
  };
}

const sameBox = (a: Box | null, b: Box | null) =>
  a === b ||
  (a !== null &&
    b !== null &&
    a.top === b.top &&
    a.left === b.left &&
    a.width === b.width &&
    a.height === b.height);

function viewport(): Size {
  return { width: window.innerWidth, height: window.innerHeight };
}

/** Clicks, presses and menus outside the card never reach the window. */
function swallow(event: SyntheticEvent) {
  event.preventDefault();
  event.stopPropagation();
}

const SWALLOW = {
  onPointerDown: swallow,
  onMouseDown: swallow,
  onClick: swallow,
  onDoubleClick: swallow,
  onContextMenu: swallow,
};

const MOVE = "motion-safe:duration-[var(--dur-short)] motion-safe:ease-[var(--ease-out)]";

/** Dim + blur from theme tokens: the dark text colour in light mode, the background in dark mode. */
const TINT =
  "[--tour-tint:color-mix(in_oklch,var(--foreground)_40%,transparent)] dark:[--tour-tint:color-mix(in_oklch,var(--background)_65%,transparent)]";

const PANEL = cn(
  "fixed z-50 bg-[var(--tour-tint)] backdrop-blur-[3px]",
  "motion-safe:transition-[top,left,width,height]",
  MOVE,
);

function Panels({ hole }: { hole: Box | null }) {
  if (hole === null) {
    return <div aria-hidden className={cn(PANEL, "inset-0")} {...SWALLOW} />;
  }
  const bottom = hole.top + hole.height;
  const right = hole.left + hole.width;
  return (
    <>
      <div
        aria-hidden
        className={PANEL}
        style={{ top: 0, left: 0, width: "100vw", height: Math.max(0, hole.top) }}
        {...SWALLOW}
      />
      <div
        aria-hidden
        className={PANEL}
        style={{ top: bottom, left: 0, width: "100vw", height: `max(0px, calc(100vh - ${bottom}px))` }}
        {...SWALLOW}
      />
      <div
        aria-hidden
        className={PANEL}
        style={{ top: hole.top, left: 0, width: Math.max(0, hole.left), height: hole.height }}
        {...SWALLOW}
      />
      <div
        aria-hidden
        className={PANEL}
        style={{ top: hole.top, left: right, width: `max(0px, calc(100vw - ${right}px))`, height: hole.height }}
        {...SWALLOW}
      />
      {/* The target stays sharp but is not clickable. */}
      <div
        aria-hidden
        className="fixed z-50"
        style={{ top: hole.top, left: hole.left, width: hole.width, height: hole.height }}
        {...SWALLOW}
      />
    </>
  );
}

function TipButton({
  label,
  children,
  ...props
}: { label: string; children: ReactNode } & ComponentProps<typeof Button>) {
  return (
    <Tooltip>
      <TooltipTrigger render={<Button type="button" size="sm" aria-label={label} {...props} />}>
        {children}
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  );
}

const MENU_ROWS: (string | null)[] = [
  "Open Dotlore",
  "Sync Now",
  "Unlock…",
  null,
  "Settings…",
  null,
  "Check for Updates…",
  "About Dotlore",
  null,
  "Quit Dotlore",
];

/** A small picture of the status item with its menu open (labels from `tray.rs`). */
function MenuBarPicture() {
  return (
    <div
      role="img"
      aria-label="The Dotlore item in the menu bar, with its menu open"
      className="flex flex-col items-end gap-1.5 rounded-2xl bg-muted p-3"
    >
      <div aria-hidden className="flex h-6 w-full items-center justify-end gap-3 rounded-lg bg-background px-2 text-xs text-muted-foreground">
        <span>Wed 9:41</span>
        <span className="flex size-5 items-center justify-center rounded-md bg-foreground/10">
          <img src="/logo_256.png" alt="" className="size-4" />
        </span>
      </div>
      <ul aria-hidden className="w-44 rounded-lg bg-popover py-1 text-xs text-popover-foreground shadow-md ring-1 ring-foreground/10">
        {MENU_ROWS.map((row, index) =>
          row === null ? (
            <li key={`sep-${index}`} className="my-1 h-px bg-border" />
          ) : (
            <li key={row} className="px-3 py-0.5">
              {row}
            </li>
          ),
        )}
      </ul>
    </div>
  );
}

type TourOverlayProps = {
  /** Finish, Skip tour or Esc. */
  onEnd: () => void;
  steps?: TourStep[];
};

/**
 * The guided tour: dims and blurs everything but the current step's
 * `data-tour` target and shows a legend card beside it. Renders nothing
 * before mount (SSR).
 */
export function TourOverlay({ onEnd, steps = TOUR_STEPS }: TourOverlayProps) {
  const [mounted, setMounted] = useState(false);
  const [index, setIndex] = useState(0);
  const [hole, setHole] = useState<Box | null>(null);
  const [view, setView] = useState<Size>({ width: 0, height: 0 });
  const [cardSize, setCardSize] = useState<Size | null>(null);
  const cardRef = useRef<HTMLDivElement>(null);
  const skipRef = useRef<HTMLButtonElement>(null);
  const backRef = useRef<HTMLButtonElement>(null);
  const nextRef = useRef<HTMLButtonElement>(null);
  const legendRef = useRef<HTMLDivElement>(null);
  const titleId = useId();
  const textId = useId();

  const count = steps.length;
  const step = steps[Math.min(index, count - 1)];
  const last = index >= count - 1;
  const legend = step?.extra === "icon-legend";

  useEffect(() => {
    setMounted(true);
  }, []);

  // Measure the target now, and again whenever the window or its content moves.
  useLayoutEffect(() => {
    if (!mounted || !step) return;
    let frame = 0;
    const measure = () => {
      const next = measureHole(step);
      setHole((current) => (sameBox(current, next) ? current : next));
      const size = viewport();
      setView((current) =>
        current.width === size.width && current.height === size.height ? current : size,
      );
    };
    const schedule = () => {
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(measure);
    };
    measure();
    window.addEventListener("resize", schedule);
    // Capture: the sidebar and tree scroll inside their own containers.
    window.addEventListener("scroll", schedule, true);
    const resized = new ResizeObserver(schedule);
    resized.observe(document.body);
    // A target may only appear once its view has loaded.
    const changed = new MutationObserver(schedule);
    changed.observe(document.body, { childList: true, subtree: true });
    return () => {
      cancelAnimationFrame(frame);
      window.removeEventListener("resize", schedule);
      window.removeEventListener("scroll", schedule, true);
      resized.disconnect();
      changed.disconnect();
    };
  }, [mounted, step]);

  useLayoutEffect(() => {
    const card = cardRef.current;
    if (!card) return;
    const size = { width: card.offsetWidth, height: card.offsetHeight };
    setCardSize((current) =>
      current && current.width === size.width && current.height === size.height ? current : size,
    );
  });

  // Focus moves into the card itself (not onto a button, whose tooltip would
  // open on focus), and back to the card when the focused button went away or
  // was disabled (Back on the first step); Enter on Back stays on Back.
  useEffect(() => {
    if (!mounted) return;
    const active = document.activeElement;
    const inCard = active instanceof HTMLElement && cardRef.current?.contains(active);
    const disabled = active instanceof HTMLButtonElement && active.disabled;
    if (!inCard || disabled) cardRef.current?.focus();
  }, [mounted, index]);

  const go = useCallback(
    (key: string) => {
      const next = tourKey({ index, count }, key);
      if (next === "end") onEnd();
      else setIndex(next.index);
    },
    [index, count, onEnd],
  );

  useEffect(() => {
    if (!mounted) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Tab") {
        const stops = ([
          legendRef.current,
          skipRef.current,
          backRef.current,
          nextRef.current,
        ] as (HTMLElement | null)[]).filter(
          (element): element is HTMLElement =>
            element !== null && !(element instanceof HTMLButtonElement && element.disabled),
        );
        if (stops.length === 0) return;
        event.preventDefault();
        const at = stops.indexOf(document.activeElement as HTMLElement);
        const move = event.shiftKey ? -1 : 1;
        const next = at === -1 ? 0 : (at + move + stops.length) % stops.length;
        stops[next]?.focus();
        return;
      }
      if (event.key !== "ArrowLeft" && event.key !== "ArrowRight" && event.key !== "Escape") {
        return;
      }
      event.preventDefault();
      event.stopPropagation();
      go(event.key);
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [mounted, go]);

  if (!mounted || !step) return null;

  const width = Math.min(legend ? LEGEND_WIDTH : CARD_WIDTH, Math.max(0, view.width - MARGIN * 2));
  const size = cardSize ?? { width, height: 180 };
  const position = placeCard(hole, size, view, step.placement);

  return createPortal(
    <div className={TINT}>
      <Panels hole={hole} />
      <div
        ref={cardRef}
        role="dialog"
        aria-modal="true"
        tabIndex={-1}
        aria-labelledby={titleId}
        aria-describedby={textId}
        className={cn(
          "fixed z-50 flex flex-col gap-3 rounded-3xl bg-popover p-5 text-popover-foreground shadow-lg ring-1 ring-foreground/10 outline-none",
          "motion-safe:transition-[top,left]",
          MOVE,
        )}
        style={{
          top: position.top,
          left: position.left,
          width,
          maxHeight: `calc(100vh - ${MARGIN * 2}px)`,
        }}
      >
        <div className="flex flex-col gap-1.5">
          <h2 id={titleId} className="font-heading text-base font-medium text-foreground">
            {step.title}
          </h2>
          <p id={textId} className="text-sm text-muted-foreground">
            {step.text}
          </p>
        </div>
        {step.extra === "menu-bar" && !isWindows ? <MenuBarPicture /> : null}
        {legend ? (
          // Focusable so the keyboard can scroll it in a small window.
          <div
            ref={legendRef}
            tabIndex={0}
            role="region"
            aria-label="Icons and marks"
            className="min-h-0 flex-1 overflow-y-auto rounded-2xl p-2 outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50"
          >
            <IconLegend />
          </div>
        ) : null}
        <div className="flex shrink-0 items-center gap-2">
          <span className="text-xs tabular-nums text-muted-foreground">
            {index + 1} / {count}
          </span>
          <TipButton ref={skipRef} label="Skip tour" variant="ghost" onClick={onEnd}>
            Skip tour
          </TipButton>
          <span className="flex-1" />
          <TipButton
            ref={backRef}
            label="Back"
            variant="outline"
            disabled={index === 0}
            onClick={() => go("ArrowLeft")}
          >
            Back
          </TipButton>
          <TipButton
            ref={nextRef}
            label={last ? "Finish" : "Next"}
            onClick={() => (last ? onEnd() : go("ArrowRight"))}
          >
            {last ? "Finish" : "Next"}
          </TipButton>
        </div>
      </div>
      <div aria-live="polite" className="sr-only">
        {`Step ${index + 1} of ${count}: ${step.title}`}
      </div>
    </div>,
    document.body,
  );
}
