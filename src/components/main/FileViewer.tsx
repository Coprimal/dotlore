import { Compartment, EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { WrapText } from "lucide-react";
import { useEffect, useRef, useState, type ReactNode } from "react";

import { FileHeaderActions } from "@/components/layout/RootActions";
import { LockedPlaceholder } from "@/components/security/UnlockDialog";
import { Button } from "@/components/ui/button";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { viewerExtensions } from "@/lib/cm";
import { friendlyError } from "@/lib/errors";
import { encryptionStatus, listenSession, readFile } from "@/lib/ipc";
import { composeLivePath } from "@/lib/path";
import { useRoots } from "@/lib/roots";
import {
  isLockedError,
  type FileContent,
  type SessionPayload,
} from "@/lib/types";
import { cn } from "@/lib/utils";

const WORD_WRAP_KEY = "dotlore.wordWrap";

/** Wrapped by default; only an explicit "0" turns it off. */
function readWordWrap(): boolean {
  try {
    return localStorage.getItem(WORD_WRAP_KEY) !== "0";
  } catch {
    return true;
  }
}

function writeWordWrap(on: boolean): void {
  try {
    localStorage.setItem(WORD_WRAP_KEY, on ? "1" : "0");
  } catch {
    // Quota or private-mode.
  }
}

type FileViewerProps = {
  slug: string;
  rel: string;
};

function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / (1024 * 1024)).toFixed(1)} MB`;
}

function errorMessage(error: unknown): string {
  if (typeof error === "string") return error;
  if (error instanceof Error) return error.message;
  return "Could not read file";
}

function ReadOnlyEditor({
  rel,
  text,
  wrap,
}: {
  rel: string;
  text: string;
  wrap: boolean;
}) {
  const parentRef = useRef<HTMLDivElement>(null);
  const viewRef = useRef<EditorView | null>(null);
  const wrapSlot = useRef(new Compartment());
  const wrapRef = useRef(wrap);
  wrapRef.current = wrap;

  useEffect(() => {
    const parent = parentRef.current;
    if (!parent) return;
    const view = new EditorView({
      state: EditorState.create({
        doc: text,
        extensions: [
          ...viewerExtensions(rel),
          wrapSlot.current.of(wrapRef.current ? EditorView.lineWrapping : []),
        ],
      }),
      parent,
    });
    viewRef.current = view;
    return () => {
      viewRef.current = null;
      view.destroy();
    };
  }, [rel, text]);

  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    view.dispatch({
      effects: wrapSlot.current.reconfigure(wrap ? EditorView.lineWrapping : []),
    });
  }, [wrap]);

  return <div ref={parentRef} className="min-h-0 flex-1 overflow-hidden" />;
}

function WordWrapButton({
  pressed,
  disabled,
  onToggle,
}: {
  pressed: boolean;
  disabled: boolean;
  onToggle: () => void;
}) {
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <Button
            type="button"
            variant="ghost"
            size="icon-xs"
            className={cn(
              "text-muted-foreground",
              pressed && "bg-muted text-foreground",
            )}
            disabled={disabled}
            aria-label="Word wrap"
            aria-pressed={pressed}
            onClick={onToggle}
          />
        }
      >
        <WrapText className="size-3.5" aria-hidden />
      </TooltipTrigger>
      <TooltipContent>Word wrap</TooltipContent>
    </Tooltip>
  );
}

type FilePaneProps = {
  rel: string;
  /** `null` while loading. */
  content: FileContent | null;
  error: string | null;
  actions: ReactNode;
};

export function FilePane({ rel, content, error, actions }: FilePaneProps) {
  const [wrap, setWrap] = useState(readWordWrap);

  let body: ReactNode;
  if (error && isLockedError(error)) {
    body = <LockedPlaceholder />;
  } else if (error) {
    const { title, detail } = friendlyError(error);
    body = <Message detail={detail === title ? undefined : detail}>{title}</Message>;
  } else if (!content) {
    body = <FileContentSkeleton />;
  } else if (content.too_large) {
    body = (
      <Message>{`File too large to preview (${formatBytes(content.bytes_len)})`}</Message>
    );
  } else if (content.binary) {
    body = <Message>{`Binary file — ${formatBytes(content.bytes_len)}`}</Message>;
  } else if (content.text !== null) {
    body = <ReadOnlyEditor rel={rel} text={content.text} wrap={wrap} />;
  } else {
    body = <Message>Could not preview this file.</Message>;
  }

  return (
    <div data-tour="file-viewer" className="flex h-full min-h-0 flex-col">
      <header className="flex h-row shrink-0 items-center gap-3 border-b border-border px-4">
        <span className="min-w-0 flex-1 truncate font-mono text-xs" title={rel}>
          {rel}
        </span>
        <span className="shrink-0 tabular-nums text-xs text-muted-foreground">
          {content ? formatBytes(content.bytes_len) : ""}
        </span>
        <div className="flex shrink-0 items-center gap-0.5">
          <WordWrapButton
            pressed={wrap}
            disabled={content?.text == null}
            onToggle={() => {
              setWrap((current) => {
                const next = !current;
                writeWordWrap(next);
                return next;
              });
            }}
          />
          {actions}
        </div>
      </header>
      {body}
    </div>
  );
}

/**
 * What a `dotlore://session` event does to a viewer: an unlock, or
 * encryption turning off, re-reads a pane that shows the locked
 * placeholder; a lock re-reads any other pane
 * (shown or still loading), so plaintext already on screen is dropped and
 * a Secret file comes back as the locked placeholder.
 */
export function sessionAction(
  payload: SessionPayload,
  paneLocked: boolean,
): "reread" | "none" {
  if (paneLocked) {
    return payload.unlocked || !payload.encryption_on ? "reread" : "none";
  }
  return payload.encryption_on && !payload.unlocked ? "reread" : "none";
}

export function FileViewer({ slug, rel }: FileViewerProps) {
  const { roots } = useRoots();
  const root = roots.find((row) => row.slug === slug) ?? null;

  const [content, setContent] = useState<FileContent | null>(null);
  const [error, setError] = useState<string | null>(null);
  /** Bumped to read again once the session locks or unlocks. */
  const [readGen, setReadGen] = useState(0);
  const locked = error !== null && isLockedError(error);
  const lockedRef = useRef(locked);
  lockedRef.current = locked;

  useEffect(() => {
    let cancelled = false;
    setContent(null);
    setError(null);
    void readFile(slug, rel)
      .then((file) => {
        if (!cancelled) setContent(file);
      })
      .catch((cause: unknown) => {
        if (!cancelled) setError(errorMessage(cause));
      });
    return () => {
      cancelled = true;
    };
  }, [slug, rel, readGen]);

  // One subscription for the viewer's life: a lock drops what is shown at
  // once and reads again; an unlock reads a locked pane again. A lock that
  // landed before the listener registered is caught by one status check.
  useEffect(() => {
    let live = true;
    const apply = (payload: SessionPayload) => {
      if (!live || sessionAction(payload, lockedRef.current) === "none") return;
      setContent(null);
      setError(null);
      setReadGen((n) => n + 1);
    };
    const unlisten = listenSession(apply);
    void unlisten
      .then(() => encryptionStatus())
      .then((status) =>
        apply({
          encryption_on: status.enabled,
          unlocked: status.unlocked,
          notice: null,
        }),
      )
      .catch(() => {});
    return () => {
      live = false;
      void unlisten.then((stop) => stop());
    };
  }, []);

  // An unlock (or encryption turning off) may land while the read that
  // returned locked was in flight: check once each time the pane turns
  // locked.
  useEffect(() => {
    if (!locked) return;
    let live = true;
    void encryptionStatus()
      .then((status) => {
        if (live && (status.unlocked || !status.enabled)) {
          setReadGen((n) => n + 1);
        }
      })
      .catch(() => {});
    return () => {
      live = false;
    };
  }, [locked]);

  const livePath = root ? composeLivePath(root.path, rel) : null;

  return (
    <FilePane
      rel={rel}
      content={content}
      error={error}
      actions={<FileHeaderActions path={livePath} slug={slug} rel={rel} />}
    />
  );
}

const LINE_WIDTHS = [
  "92%",
  "78%",
  "88%",
  "64%",
  "96%",
  "71%",
  "84%",
  "55%",
  "90%",
  "68%",
  "76%",
  "48%",
];

function FileContentSkeleton() {
  return (
    <div
      role="status"
      aria-busy="true"
      aria-label="Loading file"
      className="flex min-h-0 flex-1 flex-col gap-3 overflow-hidden px-6 py-4"
    >
      {LINE_WIDTHS.map((width, index) => (
        <div
          key={index}
          aria-hidden
          className="h-3 motion-safe:animate-pulse rounded-2xl bg-muted"
          style={{ width }}
        />
      ))}
    </div>
  );
}

function Message({ children, detail }: { children: ReactNode; detail?: string }) {
  return (
    <div className="flex min-h-0 flex-1 flex-col items-center justify-center gap-2 px-6">
      <p className="text-center text-muted-foreground">{children}</p>
      {detail !== undefined && (
        <p className="max-w-full text-center font-path text-xs break-words whitespace-pre-wrap text-muted-foreground select-text">
          {detail}
        </p>
      )}
    </div>
  );
}
