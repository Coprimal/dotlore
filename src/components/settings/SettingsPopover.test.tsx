import type { ComponentProps } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { Dialog } from "@/components/ui/dialog";
import { emptyRootsState, RootsContext, type RootsContextValue } from "@/lib/roots";

import { SettingsSeedList } from "./SettingsSeedList";
import {
  SettingsNeverList,
  SettingsPanel,
  SettingsPatterns,
  SettingsPopover,
  SettingsSensitive,
  SettingsGeneral,
  SettingsSync,
} from "./SettingsPopover";
import {
  choiceAction,
  downgradeConfirmed,
  selectedOption,
} from "./EncryptionSettings";
import {
  CLOUD_CHANGED,
  defaultEncrypt,
  passwordGate,
  seenFor,
  WipeCloudDataAlert,
  wipeRequest,
  type PasswordForm,
} from "./WipeCloudDataAlert";
import type { EncryptionStatus } from "@/lib/types";

const {
  BLOCKED,
  wipeCloudData,
  encryptionStatus,
  reportError,
  clicks,
  seedLists,
  syncEffects,
  sensitivePatterns,
  builtinSensitivePatterns,
  setSensitivePatterns,
  inputs,
  deviceName,
  setDeviceName,
  listDevices,
  trashMaxMb,
  setTrashMaxMb,
  takeOpenSettings,
  dialogOpen,
} = vi.hoisted(() => ({
  takeOpenSettings: vi.fn((): Promise<boolean> => Promise.resolve(false)),
  dialogOpen: [] as (boolean | undefined)[],
  trashMaxMb: vi.fn((): Promise<number> => Promise.resolve(500)),
  setTrashMaxMb: vi.fn(async (_mb: number): Promise<void> => {}),
  inputs: new Map<
    string,
    { onBlur?: (event: { target: { value: string } }) => void }
  >(),
  deviceName: vi.fn((): Promise<string> => Promise.resolve("Thi's MacBook")),
  setDeviceName: vi.fn(async (name: string): Promise<string> => name),
  listDevices: vi.fn(
    (): Promise<
      {
        id: string;
        name: string;
        projects: number;
        last_seen: number | null;
        is_me: boolean;
      }[]
    > => Promise.resolve([]),
  ),
  BLOCKED: Symbol("blocked"),
  seedLists: new Map<string, { lines: string[]; onCommit: (lines: string[]) => void }>(),
  syncEffects: { on: false },
  sensitivePatterns: vi.fn((): Promise<string[]> => Promise.resolve([])),
  builtinSensitivePatterns: vi.fn(
    (): Promise<string[]> => Promise.resolve([]),
  ),
  setSensitivePatterns: vi.fn(
    async (_patterns: string[]): Promise<void> => {},
  ),
  wipeCloudData: vi.fn(
    async (_options: {
      encrypt: boolean;
      password?: string | null;
      seen?: { epoch_id: string | null; choice: string | null } | null;
    }): Promise<{
      readded: string[];
      failed: { slug: string; error: string }[];
      key_wrap_published: boolean;
    }> => ({ readded: [], failed: [], key_wrap_published: true }),
  ),
  encryptionStatus: vi.fn(
    (): Promise<unknown> => new Promise(() => {}),
  ),
  reportError: vi.fn(),
  clicks: new Map<
    string,
    (event: { preventDefault: () => void }) => void | Promise<void>
  >(),
}));

vi.mock("@/components/ui/button", async () => {
  const actual = await vi.importActual<typeof import("@/components/ui/button")>(
    "@/components/ui/button",
  );
  return {
    ...actual,
    Button: (props: ComponentProps<typeof actual.Button>) => {
      const key =
        typeof props.children === "string"
          ? props.children
          : props["aria-label"];
      if (typeof key === "string" && props.onClick) {
        clicks.set(
          key,
          props.onClick as (event: {
            preventDefault: () => void;
          }) => void | Promise<void>,
        );
      }
      return actual.Button(props);
    },
  };
});

vi.mock("@/components/ui/input", async () => {
  const actual = await vi.importActual<typeof import("@/components/ui/input")>(
    "@/components/ui/input",
  );
  return {
    ...actual,
    Input: (props: ComponentProps<typeof actual.Input>) => {
      if (props.id) inputs.set(props.id, props as never);
      return actual.Input(props);
    },
  };
});

// Server rendering never runs effects; run them inline where a test asks.
vi.mock("react", async () => {
  const actual = await vi.importActual<typeof import("react")>("react");
  return {
    ...actual,
    useEffect: (...args: Parameters<typeof actual.useEffect>) => {
      if (syncEffects.on) {
        args[0]();
        return;
      }
      actual.useEffect(...args);
    },
  };
});

vi.mock("@/components/settings/SettingsSeedList", async () => {
  const actual = await vi.importActual<
    typeof import("@/components/settings/SettingsSeedList")
  >("@/components/settings/SettingsSeedList");
  return {
    ...actual,
    SettingsSeedList: (
      props: ComponentProps<typeof actual.SettingsSeedList>,
    ) => {
      seedLists.set(props.id, props);
      return actual.SettingsSeedList(props);
    },
  };
});

vi.mock("@/components/ui/dialog", async () => {
  const actual = await vi.importActual<typeof import("@/components/ui/dialog")>(
    "@/components/ui/dialog",
  );
  return {
    ...actual,
    Dialog: (props: ComponentProps<typeof actual.Dialog>) => {
      dialogOpen.push(props.open);
      return actual.Dialog(props);
    },
  };
});

// The real content renders through a portal, which is empty on the server.
vi.mock("@/components/ui/alert-dialog", async () => {
  const actual = await vi.importActual<
    typeof import("@/components/ui/alert-dialog")
  >("@/components/ui/alert-dialog");
  return {
    ...actual,
    AlertDialogContent: ({ children }: { children?: React.ReactNode }) => (
      <div data-slot="alert-dialog-content">{children}</div>
    ),
  };
});

vi.mock("@/lib/ipc", () => ({
  BLOCKED,
  wipeCloudData,
  encryptionStatus,
  lock: () => Promise.resolve(),
  setLockPolicy: () => Promise.resolve(),
  changePassword: () => Promise.resolve(),
  setEncryptionChoice: () => Promise.resolve(),
  dismissEncryptionNotice: () => Promise.resolve(),
  listenCycle: () => Promise.resolve(() => {}),
  listenSession: () => Promise.resolve(() => {}),
  reportError,
  WIPE_LABEL: "Wiping cloud data…",
  subscribeWork: () => () => {},
  getWorkSnapshot: () => ({
    inflight: 0,
    syncing: 0,
    banner: null,
    taskLabel: null,
    trackConfirm: null,
    errors: [],
  }),
  defaultPatterns: () => Promise.resolve(["CLAUDE.md", "docs/"]),
  defaultIgnore: () => Promise.resolve("/chats/\n"),
  maxFileMb: () => Promise.resolve(50),
  maxSeedFolderMb: () => Promise.resolve(200),
  setDefaultPatterns: () => Promise.resolve(),
  setDefaultIgnore: () => Promise.resolve(),
  setMaxFileMb: () => Promise.resolve(),
  setMaxSeedFolderMb: () => Promise.resolve(),
  trashMaxMb,
  setTrashMaxMb,
  loginItemEnabled: () => Promise.resolve(false),
  appHome: () => Promise.resolve("/Users/demo/Library/Application Support/dotlore"),
  openAppHome: () => Promise.resolve(),
  openTrash: () => Promise.resolve(),
  setLoginItem: () => Promise.resolve(),
  patternCatalogs: () => Promise.resolve([]),
  setPatternCatalog: () => Promise.resolve(),
  sensitivePatterns,
  builtinSensitivePatterns,
  setSensitivePatterns,
  deviceName,
  setDeviceName,
  listDevices,
  takeOpenSettings,
  listenOpenSettings: () => Promise.resolve(() => {}),
}));

function wrap(
  node: React.ReactNode,
  overrides: Partial<RootsContextValue> = {},
): string {
  const value: RootsContextValue = {
    ...emptyRootsState,
    providerDir: "/Users/demo/Library/Mobile Documents/com~apple~CloudDocs",
    selectRoot: () => {},
    selectFile: () => {},
    openResolver: () => {},
    openFirstConflict: () => {},
    closeResolver: () => {},
    setResolverDirty: () => {},
    showAllProjects: () => {},
    showStarred: () => {},
    showConflicts: () => {},
    showErrors: () => {},
    showTrash: () => {},
    showHistory: () => {},
    toggleStar: () => {},
    applyProvider: () => {},
    refreshRoots: async () => {},
    inflight: 0,
    busy: false,
    locked: false,
    banner: null,
    commandErrors: [],
    setBanner: () => {},
    addProject: async () => {},
    ...overrides,
  };
  return renderToStaticMarkup(
    <RootsContext.Provider value={value}>{node}</RootsContext.Provider>,
  );
}

describe("SettingsPanel", () => {
  it("has General, Sync, Patterns, and Never-list tabs, not a popover", () => {
    const html = wrap(
      <Dialog open>
        <SettingsPanel />
      </Dialog>,
    );
    expect(html).toContain("Settings");
    expect(html).toContain("what new folders track");
    expect(html).toContain('role="tablist"');
    expect(html).toMatch(/role="tab"[^>]*>General</);
    expect(html).toMatch(/role="tab"[^>]*>Sync</);
    expect(html).toMatch(/role="tab"[^>]*>Patterns</);
    expect(html).toMatch(/role="tab"[^>]*>Never-list</);
    expect(html).not.toContain('data-slot="popover-content"');
  });

  it("has a Sensitive tab after Never-list", () => {
    const html = wrap(
      <Dialog open>
        <SettingsPanel />
      </Dialog>,
    );
    expect(html).toMatch(/role="tab"[^>]*>Sensitive</);
    expect(html).toContain('id="settings-tab-sensitive"');
    expect(html.indexOf(">Sensitive<")).toBeGreaterThan(
      html.indexOf(">Never-list<"),
    );
  });

  it("shows only appearance and login on the General tab", () => {
    const html = wrap(
      <Dialog open>
        <SettingsPanel />
      </Dialog>,
    );
    expect(html).toContain("Appearance");
    expect(html).toContain("Start at login");
    expect(html).not.toContain('aria-label="Change cloud folder"');
    expect(html).not.toContain("Max file size");
    expect(html).not.toContain("Preferences");
    expect(html).not.toContain("Size limits");
  });
});

describe("SettingsSync", () => {
  it("holds the cloud folder and the size limits", () => {
    const html = wrap(<SettingsSync onChangeFolder={() => {}} />);
    expect(html).toContain("Cloud folder");
    expect(html).toContain("Wipe cloud data");
    expect(html).toContain("Max file size");
    expect(html).toContain("Max folder size when adding");
    expect(html).toContain("every sync");
    expect(html).toContain("first added");
    expect(html).toContain("Trash size limit");
    expect(html).toMatch(/id="trash-max-mb"[^>]*min="100"/);
    expect(html).toContain("At least 100 MB");
  });

  it("saves a trash size limit of at least 100 MB only", async () => {
    setTrashMaxMb.mockClear();
    trashMaxMb.mockClear();
    wrap(<SettingsSync onChangeFolder={() => {}} />);
    inputs.get("trash-max-mb")?.onBlur?.({ target: { value: "99" } });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(setTrashMaxMb).not.toHaveBeenCalled();
    expect(trashMaxMb).toHaveBeenCalled();
    inputs.get("trash-max-mb")?.onBlur?.({ target: { value: "100" } });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(setTrashMaxMb).toHaveBeenCalledWith(100);
  });
});

/**
 * A synchronous thenable that resolves on its first call only, so a load
 * lands during a server render without re-rendering forever.
 */
function servedOnce<T>(value: T): () => Promise<T> {
  let done = false;
  return () =>
    ({
      then(resolve: (v: T) => void) {
        if (!done) {
          done = true;
          resolve(value);
        }
        return { catch() {} };
      },
    }) as unknown as Promise<T>;
}

describe("SettingsPopover", () => {
  beforeEach(() => {
    dialogOpen.length = 0;
    syncEffects.on = true;
    return () => {
      syncEffects.on = false;
    };
  });

  it("opens Settings when the tray's Settings row built the window", () => {
    takeOpenSettings.mockImplementation(servedOnce(true));
    wrap(<SettingsPopover />);
    expect(dialogOpen).toContain(true);
  });

  it("stays closed when the window opened any other way", () => {
    takeOpenSettings.mockImplementation(servedOnce(false));
    wrap(<SettingsPopover />);
    expect(dialogOpen).not.toContain(true);
  });
});

describe("SettingsSync devices", () => {
  const now = Math.floor(Date.now() / 1000);

  beforeEach(() => {
    inputs.clear();
    setDeviceName.mockReset();
    setDeviceName.mockImplementation(async (name: string) => name);
    deviceName.mockReset();
    deviceName.mockImplementation(servedOnce("Thi's MacBook"));
    listDevices.mockReset();
    listDevices.mockImplementation(
      servedOnce([
        {
          id: "a".repeat(32),
          name: "Thi's MacBook",
          projects: 3,
          last_seen: now - 120,
          is_me: true,
        },
        {
          id: "b".repeat(32),
          name: "Office iMac",
          projects: 1,
          last_seen: null,
          is_me: false,
        },
      ]),
    );
    syncEffects.on = true;
    return () => {
      syncEffects.on = false;
    };
  });

  async function settle() {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }

  it("shows this Mac's name and every connected device", () => {
    const html = wrap(<SettingsSync onChangeFolder={() => {}} />);
    expect(html).toContain("Device name");
    expect(html).toMatch(/id="device-name"[^>]*value="Thi&#x27;s MacBook"/);
    expect(html).toContain("Connected devices");
    expect(html).toContain("Office iMac");
    expect(html).toContain("This Mac");
    expect(html).toContain("3 projects");
    expect(html).toContain("1 project ·");
    expect(html).toContain("2 min ago");
    expect(html).toContain("Never synced");
  });

  it("saves the trimmed name on blur", async () => {
    wrap(<SettingsSync onChangeFolder={() => {}} />);
    inputs.get("device-name")?.onBlur?.({ target: { value: "  Work Mac " } });
    await settle();
    expect(setDeviceName).toHaveBeenCalledWith("Work Mac");
  });

  it("does not save an empty or unchanged name", async () => {
    wrap(<SettingsSync onChangeFolder={() => {}} />);
    inputs
      .get("device-name")
      ?.onBlur?.({ target: { value: " Thi's MacBook " } });
    inputs.get("device-name")?.onBlur?.({ target: { value: "   " } });
    await settle();
    expect(setDeviceName).not.toHaveBeenCalled();
  });

  it("asks for a cloud folder before listing devices", () => {
    const html = wrap(<SettingsSync onChangeFolder={() => {}} />, {
      providerDir: null,
    });
    expect(html).toContain("Choose a cloud folder to see your devices.");
    expect(html).toMatch(/id="device-name"[^>]*\sdisabled=""/);
    expect(html).not.toContain("Office iMac");
  });
});

describe("SettingsPatterns", () => {
  it("renders a searchable catalog list instead of a textarea", () => {
    const html = wrap(<SettingsPatterns />);
    expect(html).not.toMatch(/textarea/i);
    expect(html).toContain("Search");
    expect(html).toContain("Add a pattern");
    expect(html).toContain("Projects");
  });
});

describe("SettingsNeverList", () => {
  it("renders a searchable list instead of a textarea", () => {
    const html = wrap(<SettingsNeverList />);
    expect(html).not.toMatch(/textarea/i);
    expect(html).toContain("Search");
    expect(html).toContain("Add an entry");
    expect(html).not.toContain("DropdownMenuRadioGroup");
    expect(html).not.toContain("Default never-list");
    expect(html).toContain("agent folders");
  });
});

describe("SettingsSensitive", () => {
  const loaded = ["*.pem", "id_rsa", "!credentials*.md"];

  beforeEach(() => {
    clicks.clear();
    seedLists.clear();
    setSensitivePatterns.mockReset();
    setSensitivePatterns.mockResolvedValue(undefined);
    let served = false;
    // A synchronous thenable, served once, so the load lands during render.
    builtinSensitivePatterns.mockReset();
    builtinSensitivePatterns.mockResolvedValue([]);
    sensitivePatterns.mockReset();
    sensitivePatterns.mockImplementation(
      () =>
        ({
          then(done: (lines: string[]) => void) {
            if (!served) {
              served = true;
              done(loaded);
            }
            return { catch() {} };
          },
        }) as unknown as Promise<string[]>,
    );
    syncEffects.on = true;
    return () => {
      syncEffects.on = false;
    };
  });

  async function settle() {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }

  it("shows the loaded patterns with the hint and placeholder", () => {
    const html = wrap(<SettingsSensitive />);
    expect(html).toContain('id="sensitive-patterns"');
    expect(html).toContain('placeholder="e.g. *.pem"');
    expect(html).toContain(
      "Files matching these names are marked sensitive and need confirmation before tracking. A line starting with ! makes an exception to your custom lines only; built-in lines always apply.",
    );
    for (const line of loaded) expect(html).toContain(`Remove ${line}`);
  });

  it("locks the builtin lines and keeps Remove on custom ones", () => {
    let served = false;
    builtinSensitivePatterns.mockImplementation(
      () =>
        ({
          then(done: (lines: string[]) => void) {
            if (!served) {
              served = true;
              done(["*.pem", "!credentials*.md"]);
            }
            return { catch() {} };
          },
        }) as unknown as Promise<string[]>,
    );
    const html = wrap(<SettingsSensitive />);
    expect(html).not.toContain("Remove *.pem");
    expect(html).not.toContain("Remove !credentials*.md");
    expect(html).toContain('aria-label="Built in: always sensitive"');
    expect(html).toContain(
      'aria-label="Built in exception: not sensitive unless a custom line matches"',
    );
    expect(html).toContain("Remove id_rsa");
  });

  it("saves the new list when a line is added", async () => {
    wrap(<SettingsSensitive />);
    seedLists.get("sensitive-patterns")?.onCommit([...loaded, "*.secret"]);
    await settle();
    expect(setSensitivePatterns).toHaveBeenCalledWith([...loaded, "*.secret"]);
  });

  it("saves the new list when a line is removed", async () => {
    wrap(<SettingsSensitive />);
    await clicks.get("Remove id_rsa")?.({ preventDefault: () => {} });
    await settle();
    expect(setSensitivePatterns).toHaveBeenCalledWith([
      "*.pem",
      "!credentials*.md",
    ]);
  });

  it("does not save while locked", async () => {
    const html = wrap(<SettingsSensitive />, { locked: true });
    expect(html).toMatch(/id="sensitive-patterns"[^>]*disabled/);
    seedLists.get("sensitive-patterns")?.onCommit(["*.pem"]);
    await settle();
    expect(setSensitivePatterns).not.toHaveBeenCalled();
  });
});

function toolbarOf(html: string): string {
  const start = html.indexOf('data-slot="seed-list-toolbar"');
  const end = html.indexOf('data-slot="seed-list-items"');
  expect(start).toBeGreaterThan(-1);
  expect(end).toBeGreaterThan(start);
  return html.slice(start, end);
}

describe("seed list toolbar", () => {
  it("puts the catalog, search, add input and Add on one compact row in Patterns", () => {
    const bar = toolbarOf(wrap(<SettingsPatterns />));
    expect(bar).toContain("Projects");
    expect(bar).toContain('placeholder="Search"');
    expect(bar).toContain('placeholder="Add a pattern"');
    expect(bar).toContain(">Add<");
    expect(bar).not.toContain("h-9");
  });

  it("puts search, add input and Add on one compact row in Never-list", () => {
    const bar = toolbarOf(wrap(<SettingsNeverList />));
    expect(bar).toContain('placeholder="Search"');
    expect(bar).toContain('placeholder="Add an entry"');
    expect(bar).toContain(">Add<");
    expect(bar).not.toContain("h-9");
  });
});

describe("seed list hint", () => {
  function hintBetween(html: string, hint: string) {
    const bar = html.indexOf('data-slot="seed-list-toolbar"');
    const at = html.indexOf(hint);
    const items = html.indexOf('data-slot="seed-list-items"');
    expect(at).toBeGreaterThan(bar);
    expect(at).toBeLessThan(items);
  }

  it("shows the short Patterns hint under the toolbar", () => {
    const html = wrap(<SettingsPatterns />);
    hintBetween(
      html,
      "Applies to folders added from now on. Apply tracks new matches in current ones.",
    );
  });

  it("shows the short Never-list hint under the toolbar", () => {
    const html = wrap(<SettingsNeverList />);
    hintBetween(html, "Applies to projects and agent folders added from now on.");
    expect(html).not.toContain("One list for projects and agent folders.");
  });
});

describe("SettingsSeedList", () => {
  it("renders each line with a remove button", () => {
    const html = wrap(
      <SettingsSeedList
        id="seed-lines"
        label="Default patterns"
        hint="Applies the next time a project or agent folder is added. Folders already added stay as they are."
        lines={["CLAUDE.md", "docs/"]}
        disabled={false}
        addPlaceholder="Add a pattern"
        onCommit={() => {}}
      />,
    );
    expect(html).toContain("CLAUDE.md");
    expect(html).toContain("docs/");
    expect(html).toContain('aria-label="Remove CLAUDE.md"');
    expect(html).toContain('aria-label="Remove docs/"');
  });
});

/** A merged, plain cloud: what the plain-wipe tests' dialog showed. */
const PLAIN_STATUS: EncryptionStatus = {
  enabled: false,
  unlocked: false,
  policy: { kind: "until_quit" },
  outdated_devices: [],
  notice: null,
  choice: "plain",
  joining: false,
  settings_merged: true,
  cloud_has_peer_data: true,
  epoch_id: "e1",
  enabled_by: null,
  key_cached: false,
};

const PLAIN_WIPE = {
  encrypt: false,
  seen: { epoch_id: "e1", choice: "plain" },
};

/** 10 code points, 20 UTF-16 units. */
const GOOD_PASSWORD = "🔑".repeat(10);

const GOOD_FORM: PasswordForm = {
  password: GOOD_PASSWORD,
  confirm: GOOD_PASSWORD,
  understood: true,
};

describe("Wipe cloud data", () => {
  beforeEach(() => {
    clicks.clear();
    wipeCloudData.mockReset();
    wipeCloudData.mockResolvedValue({
      readded: [],
      failed: [],
      key_wrap_published: true,
    });
    reportError.mockReset();
  });

  async function clickWipe() {
    await clicks.get("Wipe")?.({ preventDefault: () => {} });
    // The action fires `void confirm()`; let it settle.
    await new Promise((resolve) => setTimeout(resolve, 0));
  }

  function renderAlert(
    overrides: Partial<RootsContextValue> = {},
    props: Partial<ComponentProps<typeof WipeCloudDataAlert>> = {},
  ) {
    const onOpenChange = vi.fn();
    const html = wrap(
      <WipeCloudDataAlert
        open
        onOpenChange={onOpenChange}
        initialEncrypt={false}
        compareAndSet
        initialStatus={PLAIN_STATUS}
        {...props}
      />,
      overrides,
    );
    return { html, onOpenChange };
  }

  it("renders an icon-only Wipe button left of the folder button, and the dialog copy", () => {
    const html = wrap(<SettingsSync onChangeFolder={() => {}} />);
    expect(html).not.toContain("Wipe cloud data…");
    expect(clicks.get("Wipe cloud data")).toBeTypeOf("function");
    const wipeAt = html.indexOf('aria-label="Wipe cloud data"');
    const folderAt = html.indexOf('aria-label="Go to cloud folder"');
    expect(wipeAt).toBeGreaterThan(-1);
    expect(wipeAt).toBeLessThan(folderAt);

    const { html: alert } = renderAlert();
    expect(alert).toContain("Wipe all synced data?");
    expect(alert).toContain("Files in your projects are not touched.");
    expect(alert).toContain("Cancel");
    expect(alert).toContain("Wipe");
  });

  it("does not wipe just by rendering the dialog", () => {
    const { html } = renderAlert();
    expect(html).toContain('data-slot="alert-dialog-cancel"');
    expect(wipeCloudData).not.toHaveBeenCalled();
  });

  it("starts the Encrypt sensitive files box from defaultEncrypt", () => {
    const base: EncryptionStatus = { ...PLAIN_STATUS, choice: null, epoch_id: null };
    const cases: [string, Partial<EncryptionStatus>, boolean][] = [
      ["enabled", { enabled: true, choice: "encrypted" }, true],
      ["enabled with a racing plain choice", { enabled: true, choice: "plain" }, true],
      ["plain", { choice: "plain" }, false],
      ["undecided", { choice: null }, true],
      ["undecided after a race", { choice: "encrypted" }, true],
    ];
    for (const [name, patch, want] of cases) {
      expect(defaultEncrypt({ ...base, ...patch }), name).toBe(want);
    }
  });

  it("invokes wipe_cloud_data once on Wipe, then refreshes and closes", async () => {
    const refreshRoots = vi.fn(async () => {});
    const { onOpenChange } = renderAlert({ refreshRoots });

    await clickWipe();

    expect(wipeCloudData).toHaveBeenCalledOnce();
    expect(wipeCloudData).toHaveBeenCalledWith(PLAIN_WIPE);
    expect(refreshRoots).toHaveBeenCalledOnce();
    expect(onOpenChange).toHaveBeenCalledWith(false);
    expect(reportError).not.toHaveBeenCalled();
  });

  it("closes before the wipe finishes, so the window stays usable", async () => {
    let finish = (_: {
      readded: string[];
      failed: { slug: string; error: string }[];
      key_wrap_published: boolean;
    }) => {};
    wipeCloudData.mockReturnValueOnce(
      new Promise((resolve) => {
        finish = resolve;
      }),
    );
    const { onOpenChange } = renderAlert();

    void clicks.get("Wipe")?.({ preventDefault: () => {} });

    expect(onOpenChange).toHaveBeenCalledWith(false);
    expect(wipeCloudData).toHaveBeenCalledOnce();
    expect(wipeCloudData).toHaveBeenCalledWith(PLAIN_WIPE);
    finish({ readded: [], failed: [], key_wrap_published: true });
  });

  it("does not refresh when the task slot is taken", async () => {
    wipeCloudData.mockResolvedValueOnce(
      BLOCKED as unknown as {
        readded: string[];
        failed: { slug: string; error: string }[];
        key_wrap_published: boolean;
      },
    );
    const refreshRoots = vi.fn(async () => {});
    renderAlert({ refreshRoots });

    await clickWipe();

    expect(wipeCloudData).toHaveBeenCalledWith(PLAIN_WIPE);
    expect(refreshRoots).not.toHaveBeenCalled();
    expect(reportError).not.toHaveBeenCalled();
  });

  it("banners the projects that could not be rebuilt", async () => {
    wipeCloudData.mockResolvedValueOnce({
      readded: ["alpha"],
      failed: [
        { slug: "beta", error: "x" },
        { slug: "gamma", error: "y" },
      ],
      key_wrap_published: true,
    });
    renderAlert();

    await clickWipe();

    expect(wipeCloudData).toHaveBeenCalledWith(PLAIN_WIPE);
    expect(reportError).toHaveBeenCalledWith(
      "Could not rebuild: beta, gamma. Add them again from the sidebar.",
    );
  });

  it("closes without crashing when the wipe throws", async () => {
    wipeCloudData.mockRejectedValueOnce(new Error("boom"));
    const refreshRoots = vi.fn(async () => {});
    const { onOpenChange } = renderAlert({ refreshRoots });

    await clickWipe();

    expect(wipeCloudData).toHaveBeenCalledWith(PLAIN_WIPE);
    expect(refreshRoots).not.toHaveBeenCalled();
    expect(onOpenChange).toHaveBeenCalledWith(false);
  });

  it("gates a new password on 10 code points, a matching confirm and I understand", () => {
    const fivePairs = "🔑".repeat(5); // 10 UTF-16 units, 5 code points
    const cases: [string, PasswordForm, boolean][] = [
      ["valid", GOOD_FORM, true],
      ["5 code points", { password: fivePairs, confirm: fivePairs, understood: true }, false],
      ["9 characters", { password: "123456789", confirm: "123456789", understood: true }, false],
      ["confirm differs", { ...GOOD_FORM, confirm: `${GOOD_PASSWORD}x` }, false],
      ["not understood", { ...GOOD_FORM, understood: false }, false],
    ];
    for (const [name, form, ok] of cases) {
      expect(passwordGate(form).ok, name).toBe(ok);
      expect(passwordGate(form).hint === null, name).toBe(ok);
    }
  });

  it("sends seen unless a forgot-password wipe encrypts, and waits for a merged status", () => {
    const empty: PasswordForm = { password: "", confirm: "", understood: false };
    const seenPlain = { epoch_id: "e1", choice: "plain" };
    const ENCRYPTED: EncryptionStatus = {
      ...PLAIN_STATUS,
      enabled: true,
      choice: "encrypted",
      epoch_id: "e2",
    };
    const UNMERGED = { ...PLAIN_STATUS, settings_merged: false };
    const cases: [string, boolean, PasswordForm, EncryptionStatus | null, boolean, unknown][] = [
      ["forgot password", true, GOOD_FORM, null, false, { encrypt: true, password: GOOD_PASSWORD }],
      ["forgot password, unmerged", true, GOOD_FORM, UNMERGED, false, { encrypt: true, password: GOOD_PASSWORD }],
      ["encrypt, compare-and-set", true, GOOD_FORM, PLAIN_STATUS, true, { encrypt: true, password: GOOD_PASSWORD, seen: seenPlain }],
      ["encrypt, compare-and-set, no status", true, GOOD_FORM, null, true, null],
      ["encrypt, compare-and-set, unmerged", true, GOOD_FORM, UNMERGED, true, null],
      ["encrypt, gate closed", true, empty, PLAIN_STATUS, true, null],
      ["encrypt, gate closed, forgot password", true, empty, PLAIN_STATUS, false, null],
      ["plain", false, empty, PLAIN_STATUS, true, PLAIN_WIPE],
      ["plain from the forgot-password dialog", false, empty, PLAIN_STATUS, false, PLAIN_WIPE],
      ["plain on an encrypted cloud", false, empty, ENCRYPTED, true, { encrypt: false, seen: { epoch_id: "e2", choice: "encrypted" } }],
      ["plain, no status", false, empty, null, true, null],
      ["plain, unmerged", false, empty, UNMERGED, false, null],
    ];
    for (const [name, encrypt, form, status, compareAndSet, want] of cases) {
      expect(wipeRequest(encrypt, form, status, compareAndSet), name).toEqual(want);
    }
    // Another Mac's change waits (R1): the paused cloud never reads as
    // merged, so the wipe that is the way out carries no `seen`.
    const escapes: [string, boolean, PasswordForm, unknown][] = [
      ["plain escape", false, empty, { encrypt: false }],
      ["encrypting escape", true, GOOD_FORM, { encrypt: true, password: GOOD_PASSWORD }],
      ["encrypting escape, gate closed", true, empty, null],
    ];
    for (const [name, encrypt, form, want] of escapes) {
      expect(wipeRequest(encrypt, form, UNMERGED, true, true), name).toEqual(want);
    }
  });

  it("acts on the first merged status since open, and blocks once the cloud moved on", () => {
    const later = { ...PLAIN_STATUS, cloud_has_peer_data: false };
    const cases: [string, EncryptionStatus | null, EncryptionStatus | null, unknown][] = [
      ["nothing pinned yet", null, null, null],
      ["unmerged, nothing pinned", null, { ...PLAIN_STATUS, settings_merged: false }, null],
      ["pinned, no newer read", PLAIN_STATUS, null, PLAIN_STATUS],
      ["same cloud state", PLAIN_STATUS, later, PLAIN_STATUS],
      ["same cloud state, re-merging", PLAIN_STATUS, { ...PLAIN_STATUS, settings_merged: false }, null],
      ["new epoch", PLAIN_STATUS, { ...PLAIN_STATUS, epoch_id: "e2" }, CLOUD_CHANGED],
      ["new choice", PLAIN_STATUS, { ...PLAIN_STATUS, choice: "encrypted" }, CLOUD_CHANGED],
      ["encryption turned on", PLAIN_STATUS, { ...PLAIN_STATUS, enabled: true }, CLOUD_CHANGED],
    ];
    for (const [name, pinned, latest, want] of cases) {
      expect(seenFor(pinned, latest), name).toBe(want);
    }
  });

  it("wipes into encryption with the gated password, without seen, from the forgot-password dialog", async () => {
    const { onOpenChange } = renderAlert(
      {},
      {
        initialEncrypt: true,
        compareAndSet: false,
        initialStatus: null,
        initialForm: GOOD_FORM,
      },
    );

    await clickWipe();

    expect(wipeCloudData).toHaveBeenCalledOnce();
    expect(wipeCloudData).toHaveBeenCalledWith({
      encrypt: true,
      password: GOOD_PASSWORD,
    });
    expect(onOpenChange).toHaveBeenCalledWith(false);
  });

  it("wipes plain without seen while another Mac's change waits", async () => {
    // The paused cloud never reads as merged; this used to hang on "Reading".
    const { html } = renderAlert(
      {},
      {
        initialStatus: {
          ...PLAIN_STATUS,
          enabled: true,
          settings_merged: false,
          joining: true,
          pendingChange: "rekey",
        },
      },
    );
    expect(html).not.toContain("Reading the cloud folder");

    await clickWipe();

    expect(wipeCloudData).toHaveBeenCalledWith({ encrypt: false });
  });

  it("hides the button when there is no provider dir", () => {
    const html = wrap(<SettingsSync onChangeFolder={() => {}} />, {
      providerDir: null,
    });
    expect(html).not.toContain('aria-label="Wipe cloud data"');
  });

  it("makes Change an icon-only button right of the folder button", () => {
    const html = wrap(<SettingsSync onChangeFolder={() => {}} />);
    expect(html).not.toContain("Change…");
    expect(clicks.get("Change cloud folder")).toBeTypeOf("function");
    expect(html.indexOf('aria-label="Change cloud folder"')).toBeGreaterThan(
      html.indexOf('aria-label="Go to cloud folder"'),
    );
  });
});

describe("Encryption choice", () => {
  const ENCRYPTED: EncryptionStatus = {
    ...PLAIN_STATUS,
    enabled: true,
    choice: "encrypted",
  };
  const UNDECIDED: EncryptionStatus = { ...PLAIN_STATUS, choice: null };

  it("selects by the epoch format first, then the choice, null while undecided", () => {
    const cases: [string, EncryptionStatus, "encrypt" | "plain" | null][] = [
      ["encrypted", ENCRYPTED, "encrypt"],
      ["encrypted with a racing plain choice", { ...ENCRYPTED, choice: "plain" }, "encrypt"],
      ["plain", PLAIN_STATUS, "plain"],
      ["undecided", UNDECIDED, null],
      ["encrypted choice on a plain cloud", { ...PLAIN_STATUS, choice: "encrypted" }, null],
    ];
    for (const [name, status, want] of cases) {
      expect(selectedOption(status), name).toBe(want);
    }
  });

  it("opens a checked wipe, an unchecked wipe, or only records plain", () => {
    expect(choiceAction(PLAIN_STATUS, "encrypt")).toBe("wipe-encrypt");
    expect(choiceAction(UNDECIDED, "encrypt")).toBe("wipe-encrypt");
    expect(choiceAction(ENCRYPTED, "plain")).toBe("wipe-plain");
    expect(choiceAction(UNDECIDED, "plain")).toBe("set-plain");
    expect(choiceAction(PLAIN_STATUS, "plain")).toBe("none");
    expect(choiceAction(ENCRYPTED, "encrypt")).toBe("none");
  });

  it("turns encryption off only once the phrase is typed", () => {
    const cases: [string, boolean][] = [
      ["turn off", true],
      ["  Turn OFF ", true],
      ["", false],
      ["turn of", false],
      ["turn off now", false],
    ];
    for (const [typed, want] of cases) {
      expect(downgradeConfirmed(typed), typed).toBe(want);
    }
  });
});

describe("SettingsGeneral", () => {
  it("offers a button to the app data folder", () => {
    const html = wrap(<SettingsGeneral />);
    expect(html).toContain("App data");
    expect(html).toContain('aria-label="Go to app data folder"');
  });

  it("offers a button to the deleted and replaced files", () => {
    const html = wrap(<SettingsGeneral />);
    expect(html).toContain("Deleted &amp; replaced files");
    expect(html).toContain('aria-label="Go to deleted and replaced files"');
  });
});
