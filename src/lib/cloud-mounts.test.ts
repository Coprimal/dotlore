import { describe, expect, it } from "vitest";

import { mountDir, mountLabel, serviceLabel } from "./cloud-mounts";

const CS = "/Users/me/Library/CloudStorage";

describe("mountLabel", () => {
  it.each([
    ["GoogleDrive", "Google Drive"],
    ["GoogleDrive-a@b.com", "Google Drive — a@b.com"],
    ["OneDrive-Personal", "OneDrive — Personal"],
    ["Dropbox", "Dropbox"],
    ["Box-Box", "Box"],
    ["ProtonDrive-x", "Proton Drive — x"],
    ["Nextcloud-x", "Nextcloud-x"],
    // Google Drive for desktop on Windows mounts `G:\My Drive`.
    ["My Drive", "Google Drive"],
  ])("labels %s as %s", (name, label) => {
    expect(mountLabel(name)).toBe(label);
  });
});

describe("mountDir", () => {
  it("syncs a Google Drive account through its own My Drive root", () => {
    expect(mountDir(`${CS}/GoogleDrive-a@b.com`)).toBe(
      `${CS}/GoogleDrive-a@b.com/My Drive`,
    );
  });

  it("syncs any other mount at its root", () => {
    expect(mountDir(`${CS}/Dropbox`)).toBe(`${CS}/Dropbox`);
  });
});

describe("serviceLabel", () => {
  it.each([
    ["/Users/me/Library/Mobile Documents/com~apple~CloudDocs/sync", "iCloud"],
    [`${CS}/GoogleDrive-a@b.com/My Drive`, "GDrive a"],
    [`${CS}/Dropbox`, "Dropbox"],
    [`${CS}/OneDrive-Personal/sync`, "OneDrive"],
    [`${CS}/Nextcloud-x`, "Nextcloud-x"],
    ["/Users/me/MEGA", "MEGA"],
    ["/", "Other"],
    ["C:\\Users\\me\\iCloudDrive\\sync", "iCloud"],
    ["C:\\Users\\me\\OneDrive\\sync", "OneDrive"],
    ["C:\\Users\\me\\OneDrive - Contoso\\sync", "OneDrive"],
    ["C:\\Users\\me\\Dropbox", "Dropbox"],
    ["G:\\My Drive\\sync", "Google Drive"],
    ["D:\\MEGA", "MEGA"],
    ["/Users/me/iCloudDrive", "iCloudDrive"],
    ["/Users/me/Sync", "Sync"],
    ["/home/me/OneDrive", "OneDrive"],
    ["/home/me/OneDrive - Contoso/sync", "OneDrive"],
    ["/home/me/Dropbox/dotlore", "Dropbox"],
    ["/home/me/Google Drive", "Google Drive"],
    ["/home/me/Nextcloud/dotlore", "Nextcloud"],
    ["/home/me/ownCloud", "ownCloud"],
    ["/home/me/MEGA/sync", "MEGA"],
    ["/home/me/Seafile/sync", "Seafile"],
    ["/home/me/SynologyDrive", "Synology Drive"],
    ["/home/me/kDrive", "kDrive"],
    ["/home/me/Tresorit", "Tresorit"],
    ["/home/me/Sync/dotlore", "Syncthing"],
    ["/home/me/notes/dotlore", "dotlore"],
  ])("labels %s as %s", (path, label) => {
    expect(serviceLabel(path)).toBe(label);
  });
});
