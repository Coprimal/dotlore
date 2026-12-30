import {
  ChevronDown,
  FolderOpen,
  Loader2,
  Pencil,
  Settings,
  Trash2,
} from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { CloudFolderButton } from "@/components/layout/CloudFolderButton";
import { ChangeCloudFolderDialog } from "@/components/settings/ChangeCloudFolderDialog";
import {
  EncryptionSettings,
  useEncryptionStatus,
} from "@/components/settings/EncryptionSettings";
import { SettingsSeedList } from "@/components/settings/SettingsSeedList";
import { nextTab } from "@/components/settings/tab-keys";
import {
  defaultEncrypt,
  WipeCloudDataAlert,
} from "@/components/settings/WipeCloudDataAlert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { Switch } from "@/components/ui/switch";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { serviceLabel } from "@/lib/cloud-mounts";
import {
  appHome,
  applyDefaultIgnore,
  applyDefaultPatterns,
  builtinSensitivePatterns,
  defaultIgnore,
  deviceName,
  listDevices,
  listenOpenSettings,
  loginItemEnabled,
  maxFileMb,
  maxSeedFolderMb,
  openAppHome,
  openTrash,
  patternCatalogs,
  sensitivePatterns,
  setDefaultIgnore,
  setDeviceName,
  setLoginItem,
  setMaxFileMb,
  setMaxSeedFolderMb,
  setPatternCatalog,
  setSensitivePatterns,
  setTrashMaxMb,
  takeOpenSettings,
  trashMaxMb,
  WIPE_LABEL,
  type PatternCatalog,
} from "@/lib/ipc";
import { computer, gitInstallCopy, gitMissingBanner, thisComputer } from "@/lib/os";
import { useRoots, useTaskLabel } from "@/lib/roots";
import { useTheme } from "@/lib/theme";
import { refreshTrashCount } from "@/lib/trash-count";
import type { DeviceRow, EncryptionStatus } from "@/lib/types";

const SETTINGS_TABS = [
  { id: "general", label: "General" },
  { id: "sync", label: "Sync" },
  { id: "patterns", label: "Patterns" },
  { id: "never", label: "Never-list" },
  { id: "sensitive", label: "Sensitive" },
  { id: "encryption", label: "Encryption" },
] as const;

type SettingsTab = (typeof SETTINGS_TABS)[number]["id"];

const TAB_IDS: readonly SettingsTab[] = SETTINGS_TABS.map(({ id }) => id);

export function ignoreToLines(text: string): string[] {
  return text.split("\n").filter((line) => line.length > 0);
}

async function commitMb(
  raw: number,
  write: (mb: number) => Promise<void>,
  read: () => Promise<number>,
  setLocal: (mb: number) => void,
  locked: boolean,
  min = 1,
) {
  if (locked) return;
  const mb = Math.round(raw);
  if (!Number.isFinite(mb) || mb < min) {
    void read()
      .then(setLocal)
      .catch(() => {});
    return;
  }
  setLocal(mb);
  try {
    await write(mb);
  } catch {
    void read()
      .then(setLocal)
      .catch(() => {});
  }
}

function SettingsLimits() {
  const { locked } = useRoots();
  const [fileMb, setFileMb] = useState(50);
  const [folderMb, setFolderMb] = useState(200);
  const [trashMb, setTrashMb] = useState(500);

  useEffect(() => {
    void Promise.all([maxFileMb(), maxSeedFolderMb(), trashMaxMb()])
      .then(([file, folder, trash]) => {
        setFileMb(file);
        setFolderMb(folder);
        setTrashMb(trash);
      })
      .catch(() => {
        // getters failed; leave the 50 / 200 / 500 placeholders
      });
  }, []);

  return (
    <section className="flex flex-col gap-3">
      <h3 className="text-label text-muted-foreground">Size limits</h3>
      <div className="flex flex-col gap-4">
        <div className="flex flex-col gap-1.5">
          <div className="flex items-center justify-between gap-3">
            <label htmlFor="max-file-mb" className="text-sm">
              Max file size
            </label>
            <div className="flex items-center gap-1.5">
              <Input
                id="max-file-mb"
                type="number"
                min={1}
                step={1}
                className="w-24"
                value={fileMb}
                disabled={locked}
                onChange={(event) => setFileMb(Number(event.target.value))}
                onBlur={() => {
                  void commitMb(fileMb, setMaxFileMb, maxFileMb, setFileMb, locked);
                }}
              />
              <span className="text-xs text-muted-foreground">MB</span>
            </div>
          </div>
          <p className="text-xs text-muted-foreground">
            Hard limit checked on every sync — a file above it is never tracked.
          </p>
        </div>
        <div className="flex flex-col gap-1.5">
          <div className="flex items-center justify-between gap-3">
            <label htmlFor="max-seed-folder-mb" className="text-sm">
              Max folder size when adding
            </label>
            <div className="flex items-center gap-1.5">
              <Input
                id="max-seed-folder-mb"
                type="number"
                min={1}
                step={1}
                className="w-24"
                value={folderMb}
                disabled={locked}
                onChange={(event) => setFolderMb(Number(event.target.value))}
                onBlur={() => {
                  void commitMb(
                    folderMb,
                    setMaxSeedFolderMb,
                    maxSeedFolderMb,
                    setFolderMb,
                    locked,
                  );
                }}
              />
              <span className="text-xs text-muted-foreground">MB</span>
            </div>
          </div>
          <p className="text-xs text-muted-foreground">
            Only applies when a project or an entry is first added, to stop a
            directory of many small files (like ~/.cursor/chats/, 4.1 GB) being
            pulled in wholesale.
          </p>
        </div>
        <div className="flex flex-col gap-1.5">
          <div className="flex items-center justify-between gap-3">
            <label htmlFor="trash-max-mb" className="text-sm">
              Trash size limit
            </label>
            <div className="flex items-center gap-1.5">
              <Input
                id="trash-max-mb"
                type="number"
                min={100}
                step={1}
                className="w-24"
                value={trashMb}
                disabled={locked}
                onChange={(event) => setTrashMb(Number(event.target.value))}
                onBlur={(event) => {
                  void commitMb(
                    Number(event.target.value),
                    async (mb) => {
                      await setTrashMaxMb(mb);
                      // A lower cap prunes at once, with no project change to re-list on.
                      void refreshTrashCount();
                    },
                    trashMaxMb,
                    setTrashMb,
                    locked,
                    100,
                  );
                }}
              />
              <span className="text-xs text-muted-foreground">MB</span>
            </div>
          </div>
          <p className="text-xs text-muted-foreground">
            {`Oldest syncs are removed from ${thisComputer()}'s trash when it grows past this. At least 100 MB.`}
          </p>
        </div>
      </div>
    </section>
  );
}

function lastSeenLabel(secs: number | null): string {
  if (secs === null) return "Never synced";
  const mins = Math.floor((Date.now() / 1000 - secs) / 60);
  if (mins < 1) return "Just now";
  if (mins < 60) return `${mins} min ago`;
  const hours = Math.floor(mins / 60);
  if (hours < 24) return `${hours} h ago`;
  return new Date(secs * 1000).toLocaleDateString();
}

/** This Mac's name and every device the cloud folder has seen. */
function SettingsDevices() {
  const { providerDir, locked } = useRoots();
  const [name, setName] = useState("");
  const [saved, setSaved] = useState("");
  const [devices, setDevices] = useState<DeviceRow[]>([]);

  function loadDevices() {
    void listDevices()
      .then(setDevices)
      .catch(() => {
        // listing failed; keep the previous rows
      });
  }

  useEffect(() => {
    void deviceName()
      .then((loaded) => {
        setName(loaded);
        setSaved(loaded);
      })
      .catch(() => {});
  }, []);

  useEffect(() => {
    if (providerDir !== null) loadDevices();
  }, [providerDir]);

  async function commit(raw: string) {
    const next = raw.trim();
    if (locked || providerDir === null || next === "" || next === saved) {
      setName(saved);
      return;
    }
    try {
      const stored = await setDeviceName(next);
      setName(stored);
      setSaved(stored);
      loadDevices();
    } catch {
      setName(saved);
    }
  }

  return (
    <section className="flex flex-col gap-3">
      <div className="flex items-center justify-between gap-3">
        <label htmlFor="device-name" className="text-sm">
          Device name
        </label>
        <Input
          id="device-name"
          className="w-56"
          maxLength={64}
          value={name}
          disabled={locked || providerDir === null}
          onChange={(event) => setName(event.target.value)}
          onBlur={(event) => {
            void commit(event.target.value);
          }}
          onKeyDown={(event) => {
            if (event.key === "Enter") event.currentTarget.blur();
          }}
        />
      </div>
      <h3 className="text-label text-muted-foreground">Connected devices</h3>
      {providerDir === null ? (
        <p className="text-xs text-muted-foreground">
          Choose a cloud folder to see your devices.
        </p>
      ) : devices.length === 0 ? (
        <p className="text-xs text-muted-foreground">
          No device has synced a project yet.
        </p>
      ) : (
        <ul className="flex flex-col gap-1.5">
          {[...devices]
            .sort((a, b) => Number(b.is_me) - Number(a.is_me))
            .map((device) => (
              <li
                key={device.id}
                className="flex items-center justify-between gap-3 rounded-2xl bg-muted/40 px-3 py-2 ring-1 ring-foreground/5"
              >
                <div className="flex min-w-0 items-center gap-2">
                  <span className="truncate text-sm">{device.name}</span>
                  {device.is_me && (
                    <Badge variant="secondary" className="font-normal">
                      {`This ${computer()}`}
                    </Badge>
                  )}
                </div>
                <span className="shrink-0 text-xs text-muted-foreground">
                  {device.projects}{" "}
                  {device.projects === 1 ? "project" : "projects"} ·{" "}
                  {lastSeenLabel(device.last_seen)}
                </span>
              </li>
            ))}
        </ul>
      )}
    </section>
  );
}

/** Global seed include-list for new projects and agent folders. */
export function SettingsPatterns() {
  const { locked } = useRoots();
  const taskLabel = useTaskLabel();
  const [catalogs, setCatalogs] = useState<PatternCatalog[]>([]);
  const [selectedId, setSelectedId] = useState("projects");
  const [lines, setLines] = useState<string[]>([]);
  const selectedIdRef = useRef(selectedId);
  selectedIdRef.current = selectedId;

  useEffect(() => {
    void patternCatalogs()
      .then((next) => {
        const chosen =
          next.find((catalog) => catalog.id === selectedIdRef.current) ??
          next[0];
        setCatalogs(next);
        if (!chosen) return;
        setSelectedId(chosen.id);
        setLines(chosen.lines);
      })
      .catch(() => {
        // getter failed; leave the catalog list empty
      });
  }, []);

  function selectCatalog(id: string) {
    const catalog = catalogs.find((item) => item.id === id);
    if (!catalog) return;
    setSelectedId(catalog.id);
    setLines(catalog.lines);
  }

  async function commit(next: string[]) {
    if (locked) return;
    const catalogId = selectedId;
    try {
      await setPatternCatalog(catalogId, next);
      setCatalogs((current) =>
        current.map((catalog) =>
          catalog.id === catalogId ? { ...catalog, lines: next } : catalog,
        ),
      );
      if (selectedIdRef.current === catalogId) setLines(next);
    } catch {
      void patternCatalogs()
        .then((nextCatalogs) => {
          const chosen =
            nextCatalogs.find(
              (catalog) => catalog.id === selectedIdRef.current,
            ) ?? nextCatalogs[0];
          setCatalogs(nextCatalogs);
          if (!chosen) return;
          setSelectedId(chosen.id);
          setLines(chosen.lines);
        })
        .catch(() => {});
    }
  }

  const selectedLabel =
    catalogs.find((catalog) => catalog.id === selectedId)?.label ?? "Projects";

  return (
    <SettingsSeedList
      id="default-patterns"
      hint="Applies to folders added from now on. Apply tracks new matches in current ones."
      lines={lines}
      disabled={locked}
      addPlaceholder="Add a pattern"
      onCommit={(next) => {
        void commit(next);
      }}
      catalog={
        <DropdownMenu>
          <DropdownMenuTrigger
            render={
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={locked}
                className="shrink-0 text-xs"
              />
            }
          >
            {selectedLabel}
            <ChevronDown aria-hidden />
          </DropdownMenuTrigger>
          <DropdownMenuContent>
            <DropdownMenuRadioGroup
              className="settings-scroll max-h-64 overflow-y-auto"
              value={selectedId}
              onValueChange={selectCatalog}
            >
              {catalogs.map((catalog) => (
                <DropdownMenuRadioItem
                  key={catalog.id}
                  value={catalog.id}
                  closeOnClick
                >
                  {catalog.label}
                </DropdownMenuRadioItem>
              ))}
            </DropdownMenuRadioGroup>
          </DropdownMenuContent>
        </DropdownMenu>
      }
      action={
        <Button
          type="button"
          variant="outline"
          size="sm"
          className="shrink-0 text-xs"
          disabled={locked || taskLabel !== null}
          onClick={() => {
            void applyDefaultPatterns().catch(() => {
              // runTask already reported the error
            });
          }}
        >
          Apply
        </Button>
      }
    />
  );
}

/** Global seed never-list for new projects and agent folders. */
export function SettingsNeverList() {
  const { locked } = useRoots();
  const taskLabel = useTaskLabel();
  const [lines, setLines] = useState<string[]>([]);

  useEffect(() => {
    void defaultIgnore()
      .then((text) => setLines(ignoreToLines(text)))
      .catch(() => {
        // getter failed; leave the list empty
      });
  }, []);

  async function commit(next: string[]) {
    if (locked) return;
    try {
      await setDefaultIgnore(`${next.join("\n")}\n`);
      setLines(next);
    } catch {
      void defaultIgnore()
        .then((text) => setLines(ignoreToLines(text)))
        .catch(() => {});
    }
  }

  return (
    <SettingsSeedList
      id="default-ignore"
      hint="Applies to projects and agent folders added from now on. Apply untracks matches in current ones; files stay on disk."
      lines={lines}
      disabled={locked}
      addPlaceholder="Add an entry"
      onCommit={(next) => {
        void commit(next);
      }}
      action={
        <Button
          type="button"
          variant="outline"
          size="sm"
          className="shrink-0 text-xs"
          disabled={locked || taskLabel !== null}
          onClick={() => {
            void applyDefaultIgnore().catch(() => {
              // runTask already reported the error
            });
          }}
        >
          Apply
        </Button>
      }
    />
  );
}

/**
 * Another Mac's re-key or downgrade waits for this Mac (R1). Wipe is then
 * the way to put this Mac's own key back, so it may not compare-and-set:
 * the paused cloud never reads as merged, and the engine would refuse.
 */
function waitingChange(status: EncryptionStatus | null): boolean {
  return (status?.pendingChange ?? null) !== null;
}

/** Names that mark a file sensitive, so tracking it needs confirmation. */
export function SettingsSensitive() {
  const { locked } = useRoots();
  const [lines, setLines] = useState<string[]>([]);
  const [builtins, setBuiltins] = useState<string[]>([]);
  const [status] = useEncryptionStatus();
  const [addedWhileOn, setAddedWhileOn] = useState(false);
  const [wipeOpen, setWipeOpen] = useState(false);

  useEffect(() => {
    void sensitivePatterns()
      .then(setLines)
      .catch(() => {
        // getter failed; leave the list empty
      });
    void builtinSensitivePatterns()
      .then(setBuiltins)
      .catch(() => {
        // getter failed; no line shows locked
      });
  }, []);

  async function commit(next: string[]) {
    if (locked) return;
    const added = next.some(
      (line) => !line.startsWith("!") && !lines.includes(line),
    );
    try {
      await setSensitivePatterns(next);
      setLines(next);
      if (added && status?.enabled === true) setAddedWhileOn(true);
    } catch {
      void sensitivePatterns()
        .then(setLines)
        .catch(() => {});
    }
  }

  return (
    <>
      {addedWhileOn && (
        <div className="mb-3 flex shrink-0 items-center justify-between gap-3 rounded-2xl bg-muted/40 p-3 ring-1 ring-foreground/5">
          <p className="text-xs text-muted-foreground">
            New pattern: earlier versions stay in cloud history until the next
            wipe.
          </p>
          <Tooltip>
            <TooltipTrigger
              render={
                <Button
                  type="button"
                  variant="outline"
                  size="xs"
                  className="shrink-0 text-destructive hover:text-destructive"
                  disabled={locked || status === null}
                  aria-label="Wipe cloud data"
                  onClick={() => setWipeOpen(true)}
                />
              }
            >
              Wipe…
            </TooltipTrigger>
            <TooltipContent>Wipe cloud data</TooltipContent>
          </Tooltip>
        </div>
      )}
      <SettingsSeedList
        id="sensitive-patterns"
        hint="Files matching these names are marked sensitive and need confirmation before tracking. A line starting with ! makes an exception to your custom lines only; built-in lines always apply."
        lines={lines}
        fixedLines={builtins}
        disabled={locked}
        addPlaceholder="e.g. *.pem"
        onCommit={(next) => {
          void commit(next);
        }}
      />
      <WipeCloudDataAlert
        open={wipeOpen}
        onOpenChange={setWipeOpen}
        initialEncrypt={status === null || defaultEncrypt(status)}
        compareAndSet={!waitingChange(status)}
      />
    </>
  );
}

/** Cloud folder and the limits every sync enforces. */
export function SettingsSync({
  onChangeFolder,
}: {
  onChangeFolder: () => void;
}) {
  const { providerDir, locked } = useRoots();
  const taskLabel = useTaskLabel();
  const wiping = taskLabel === WIPE_LABEL;
  const [wipeOpen, setWipeOpen] = useState(false);
  const [status] = useEncryptionStatus();

  const folder = providerDir === null ? "No folder" : tildePath(providerDir);

  return (
    <div className="flex flex-col divide-y divide-border/60 *:py-4 *:first:pt-0 *:last:pb-0">
      <section className="flex flex-col gap-2">
        <div className="rounded-2xl bg-muted/40 p-3 ring-1 ring-foreground/5">
          <div className="flex items-center justify-between gap-3">
            <div className="flex min-w-0 items-center gap-2">
              <span className="text-sm">Cloud folder</span>
              {providerDir !== null && (
                <Badge
                  variant="secondary"
                  className="max-w-32 truncate font-normal"
                >
                  {serviceLabel(providerDir)}
                </Badge>
              )}
            </div>
            <div className="flex shrink-0 items-center gap-1.5">
              {providerDir !== null && (
                <Tooltip>
                  <TooltipTrigger
                    render={
                      <Button
                        variant="ghost"
                        size="icon-xs"
                        className="text-destructive hover:text-destructive"
                        disabled={locked || status === null}
                        aria-label="Wipe cloud data"
                        onClick={() => setWipeOpen(true)}
                      />
                    }
                  >
                    {wiping ? (
                      <Loader2 className="size-3.5 animate-spin" aria-hidden />
                    ) : (
                      <Trash2 className="size-3.5" aria-hidden />
                    )}
                  </TooltipTrigger>
                  <TooltipContent>Wipe cloud data</TooltipContent>
                </Tooltip>
              )}
              <CloudFolderButton size="icon-xs" />
              <Tooltip>
                <TooltipTrigger
                  render={
                    <Button
                      variant="ghost"
                      size="icon-xs"
                      className="text-muted-foreground"
                      disabled={locked}
                      aria-label="Change cloud folder"
                      onClick={onChangeFolder}
                    />
                  }
                >
                  <Pencil className="size-3.5" aria-hidden />
                </TooltipTrigger>
                <TooltipContent>Change cloud folder</TooltipContent>
              </Tooltip>
            </div>
          </div>
          <Tooltip>
            <TooltipTrigger
              render={
                <button
                  type="button"
                  className="mt-1.5 block w-full min-w-0 truncate text-left font-mono text-xs text-muted-foreground"
                />
              }
            >
              {folder}
            </TooltipTrigger>
            <TooltipContent>
              {providerDir ?? "No cloud folder set"}
            </TooltipContent>
          </Tooltip>
        </div>
        <WipeCloudDataAlert
          open={wipeOpen}
          onOpenChange={setWipeOpen}
          initialEncrypt={status === null || defaultEncrypt(status)}
          compareAndSet={!waitingChange(status)}
        />
      </section>
      <SettingsDevices />
      <SettingsLimits />
    </div>
  );
}

export function SettingsGeneral() {
  const { busy, locked, loadingRoots, seeding, startTour } = useRoots();
  const [loginOn, setLoginOn] = useState(false);
  const [theme, setTheme] = useTheme();
  const [home, setHome] = useState<string | null>(null);

  useEffect(() => {
    void appHome()
      .then(setHome)
      .catch(() => {
        setHome(null);
      });
  }, []);

  useEffect(() => {
    void loginItemEnabled()
      .then(setLoginOn)
      .catch(() => {
        setLoginOn(false);
      });
  }, []);

  async function toggleLogin(on: boolean) {
    if (locked) return;
    const previous = loginOn;
    setLoginOn(on);
    try {
      await setLoginItem(on);
    } catch {
      setLoginOn(previous);
    }
  }

  return (
    <div className="flex flex-col divide-y divide-border/60 *:py-4 *:first:pt-0 *:last:pb-0">
      <div className="flex items-center justify-between gap-3">
        <span className="text-sm">Appearance</span>
        <div className="flex rounded-4xl border border-border p-0.5">
          <Button
            type="button"
            variant={theme === "light" ? "secondary" : "ghost"}
            size="xs"
            aria-pressed={theme === "light"}
            onClick={() => setTheme("light")}
          >
            Light
          </Button>
          <Button
            type="button"
            variant={theme === "dark" ? "secondary" : "ghost"}
            size="xs"
            aria-pressed={theme === "dark"}
            onClick={() => setTheme("dark")}
          >
            Dark
          </Button>
        </div>
      </div>
      <div className="flex items-center justify-between gap-3">
        <label htmlFor="start-at-login" className="text-sm">
          Start at login
        </label>
        <Switch
          id="start-at-login"
          checked={loginOn}
          disabled={locked}
          onCheckedChange={(on) => {
            void toggleLogin(on);
          }}
        />
      </div>
      <div className="flex items-center justify-between gap-3">
        <div className="flex min-w-0 flex-col">
          <span className="text-sm mb-2">App data</span>
          {home !== null && (
            <Tooltip>
              <TooltipTrigger
                render={
                  <button
                    type="button"
                    className="block min-w-0 truncate text-left font-mono text-xs text-muted-foreground"
                  />
                }
              >
                {tildePath(home)}
              </TooltipTrigger>
              <TooltipContent>{home}</TooltipContent>
            </Tooltip>
          )}
        </div>
        <Tooltip>
          <TooltipTrigger
            render={
              <Button
                variant="secondary"
                size="icon-sm"
                className="shrink-0"
                aria-label="Go to app data folder"
                onClick={() => {
                  void openAppHome().catch(() => {
                    // Folder missing or Finder is unavailable.
                  });
                }}
              />
            }
          >
            <FolderOpen className="size-4" aria-hidden />
          </TooltipTrigger>
          <TooltipContent>Go to app data folder</TooltipContent>
        </Tooltip>
      </div>
      <div className="flex items-center justify-between gap-3">
        <div className="flex min-w-0 flex-col">
          <span className="text-sm">Deleted & replaced files</span>
          <span className="text-xs text-muted-foreground">
            {`Copies of every file sync removed or overwrote on ${thisComputer()}, by day. Never synced.`}
          </span>
        </div>
        <Tooltip>
          <TooltipTrigger
            render={
              <Button
                variant="secondary"
                size="icon-sm"
                className="shrink-0"
                aria-label="Go to deleted and replaced files"
                onClick={() => {
                  void openTrash().catch(() => {
                    // Folder could not be created or Finder is unavailable.
                  });
                }}
              />
            }
          >
            <FolderOpen className="size-4" aria-hidden />
          </TooltipTrigger>
          <TooltipContent>Go to deleted and replaced files</TooltipContent>
        </Tooltip>
      </div>
      <div className="flex items-center justify-between gap-3">
        <div className="flex min-w-0 flex-col">
          <span className="text-sm">Tour</span>
          <span className="text-xs text-muted-foreground">
            A short walk through the window, with a demo project.
          </span>
        </div>
        <Tooltip>
          <TooltipTrigger render={<span className="inline-flex shrink-0" />}>
            <Button
              type="button"
              variant="secondary"
              size="sm"
              aria-label="Show the tour again"
              disabled={
                busy ||
                locked ||
                loadingRoots ||
                seeding.length > 0 ||
                !startTour
              }
              onClick={() => startTour?.()}
            >
              Show the tour again
            </Button>
          </TooltipTrigger>
          <TooltipContent>Show the tour again</TooltipContent>
        </Tooltip>
      </div>
    </div>
  );
}

export function SettingsPanel({
  onChangeFolder,
}: {
  onChangeFolder?: () => void;
}) {
  const [tab, setTab] = useState<SettingsTab>("general");

  return (
    <>
      <DialogHeader className="shrink-0 gap-4 border-b border-border px-6 pt-6 pr-14 pb-4">
        <div className="flex flex-col gap-1">
          <DialogTitle>Settings</DialogTitle>
          <DialogDescription>
            Cloud folder, appearance, and what new folders track.
          </DialogDescription>
        </div>
        <div
          role="tablist"
          aria-label="Settings sections"
          className="grid grid-cols-6 rounded-4xl border border-border p-0.5"
          onKeyDown={(event) => {
            const next = nextTab(TAB_IDS, tab, event.key);
            if (!next) return;
            event.preventDefault();
            setTab(next);
            event.currentTarget
              .querySelector<HTMLElement>(`#settings-tab-${next}`)
              ?.focus();
          }}
        >
          {SETTINGS_TABS.map(({ id, label }) => (
            <Button
              key={id}
              type="button"
              role="tab"
              id={`settings-tab-${id}`}
              aria-controls={`settings-panel-${id}`}
              aria-selected={tab === id}
              tabIndex={tab === id ? 0 : -1}
              variant={tab === id ? "default" : "ghost"}
              size="xs"
              className="w-full"
              onClick={() => setTab(id)}
            >
              {label}
            </Button>
          ))}
        </div>
      </DialogHeader>
      <div
        className={
          tab === "general" || tab === "sync" || tab === "encryption"
            ? "h-[28rem] min-h-0 shrink overflow-y-auto px-6 pt-5 pb-7"
            : "flex h-[28rem] min-h-0 shrink flex-col overflow-hidden px-6 pt-5 pb-7"
        }
      >
        {tab === "general" ? (
          <div
            role="tabpanel"
            id="settings-panel-general"
            aria-labelledby="settings-tab-general"
          >
            <SettingsGeneral />
          </div>
        ) : tab === "sync" ? (
          <div
            role="tabpanel"
            id="settings-panel-sync"
            aria-labelledby="settings-tab-sync"
          >
            <SettingsSync onChangeFolder={onChangeFolder ?? (() => {})} />
          </div>
        ) : tab === "patterns" ? (
          <div
            role="tabpanel"
            id="settings-panel-patterns"
            aria-labelledby="settings-tab-patterns"
            className="flex min-h-0 flex-1 flex-col"
          >
            <SettingsPatterns />
          </div>
        ) : tab === "sensitive" ? (
          <div
            role="tabpanel"
            id="settings-panel-sensitive"
            aria-labelledby="settings-tab-sensitive"
            className="flex min-h-0 flex-1 flex-col"
          >
            <SettingsSensitive />
          </div>
        ) : tab === "encryption" ? (
          <div
            role="tabpanel"
            id="settings-panel-encryption"
            aria-labelledby="settings-tab-encryption"
          >
            <EncryptionSettings />
          </div>
        ) : (
          <div
            role="tabpanel"
            id="settings-panel-never"
            aria-labelledby="settings-tab-never"
            className="flex min-h-0 flex-1 flex-col"
          >
            <SettingsNeverList />
          </div>
        )}
      </div>
    </>
  );
}

export function SettingsDialog({
  open,
  onOpenChange,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const [changeOpen, setChangeOpen] = useState(false);
  const pendingChange = useRef(false);

  useEffect(() => {
    if (open || !pendingChange.current) return;
    pendingChange.current = false;
    setChangeOpen(true);
  }, [open]);

  return (
    <>
      <Dialog open={open} onOpenChange={onOpenChange}>
        <DialogContent className="settings-scroll flex min-h-0 flex-col gap-0 overflow-hidden p-0 sm:max-w-xl">
          <SettingsPanel
            key={open ? "open" : "closed"}
            onChangeFolder={() => {
              pendingChange.current = true;
              onOpenChange(false);
            }}
          />
        </DialogContent>
      </Dialog>
      <ChangeCloudFolderDialog open={changeOpen} onOpenChange={setChangeOpen} />
    </>
  );
}

export const GIT_INSTALL_CMD = gitInstallCopy();
export const GIT_MISSING_BANNER = gitMissingBanner();

function tildePath(path: string): string {
  return path.replace(/^\/(?:Users|home)\/[^/]+/, "~");
}

export function SettingsPopover() {
  const [open, setOpen] = useState(false);

  useEffect(() => {
    // A window the tray's Settings row just built missed the event.
    void takeOpenSettings().then((open) => {
      if (open) setOpen(true);
    });
    const unlisten = listenOpenSettings(() => setOpen(true));
    return () => {
      void unlisten.then((fn) => fn());
    };
  }, []);

  return (
    <>
      <Button
        variant="ghost"
        size="icon-sm"
        className="text-muted-foreground"
        aria-label="Settings"
        onClick={() => setOpen(true)}
      >
        <Settings aria-hidden />
      </Button>
      <SettingsDialog open={open} onOpenChange={setOpen} />
    </>
  );
}
