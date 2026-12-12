import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { SidebarItem } from "./SidebarItem";

const { items } = vi.hoisted(() => ({
  items: new Map<string, { onClick?: () => void; disabled?: boolean }>(),
}));

// A closed menu renders nothing; flatten it so its items show up.
vi.mock("@/components/ui/context-menu", () => ({
  ContextMenu: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  ContextMenuTrigger: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  ContextMenuContent: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  ContextMenuSeparator: () => <hr />,
  ContextMenuItem: (props: {
    children: ReactNode;
    onClick?: () => void;
    disabled?: boolean;
  }) => {
    if (typeof props.children === "string") items.set(props.children, props);
    return <div role="menuitem">{props.children}</div>;
  },
}));

function renderMenu(props: Partial<Parameters<typeof SidebarItem>[0]> = {}) {
  items.clear();
  return renderToStaticMarkup(
    <SidebarItem label="Notes" onClick={() => {}} onRemove={() => {}} {...props} />,
  );
}

describe("SidebarItem context menu", () => {
  beforeEach(() => items.clear());

  it("offers Unlink between Go to location and Remove when it has a handler", () => {
    const onUnlink = vi.fn();
    const html = renderMenu({ onReveal: () => {}, onUnlink });
    const reveal = html.indexOf(">Go to location<");
    const unlink = html.indexOf(">Unlink<");
    expect(unlink).toBeGreaterThan(reveal);
    expect(html.indexOf(">Remove<")).toBeGreaterThan(unlink);
    items.get("Unlink")?.onClick?.();
    expect(onUnlink).toHaveBeenCalledOnce();
  });

  it("disables Unlink while writes are blocked", () => {
    renderMenu({ onUnlink: () => {}, writeDisabled: true });
    expect(items.get("Unlink")?.disabled).toBe(true);
  });

  it("leaves Unlink out without a handler", () => {
    expect(renderMenu()).not.toContain(">Unlink<");
  });
});

describe("SidebarItem pin menu item", () => {
  beforeEach(() => items.clear());

  it("offers Pin to top on an unpinned row and calls the handler", () => {
    const onTogglePin = vi.fn();
    renderMenu({ onTogglePin });
    items.get("Pin to top")?.onClick?.();
    expect(onTogglePin).toHaveBeenCalledOnce();
  });

  it("offers Unpin on a pinned row", () => {
    const html = renderMenu({ onTogglePin: () => {}, pinned: true });
    expect(html).toContain(">Unpin<");
    expect(html).not.toContain(">Pin to top<");
  });

  it("leaves the pin item out without a handler", () => {
    expect(renderMenu()).not.toContain("Pin to top");
  });
});

describe("SidebarItem rename menu item", () => {
  beforeEach(() => items.clear());

  it("offers Rename… before Go to location, disabled while writes are blocked", () => {
    const html = renderMenu({ onRename: () => {}, onReveal: () => {}, writeDisabled: true });
    expect(html.indexOf(">Rename…<")).toBeGreaterThan(-1);
    expect(html.indexOf(">Rename…<")).toBeLessThan(html.indexOf(">Go to location<"));
    expect(items.get("Rename…")?.disabled).toBe(true);
  });

  it("shows the menu for a row whose only handler is Rename…", () => {
    const onRename = vi.fn();
    renderMenu({ onRemove: undefined, onRename });
    items.get("Rename…")?.onClick?.();
    expect(onRename).toHaveBeenCalledOnce();
  });

  it("leaves Rename… out without a handler", () => {
    expect(renderMenu()).not.toContain("Rename…");
  });
});
