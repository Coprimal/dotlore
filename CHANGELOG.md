## v0.14.0 (2026-12-30)

### Platform

- **Dotlore for Linux.** The same app now runs on Linux desktops with GTK 3 and WebKitGTK 4.1 (Ubuntu 22.04+, Debian 12+, Fedora 39+), on x86_64 and aarch64. Pick the AppImage, the `.deb` or the `.rpm` from the release, named `Dotlore-linux-<arch>`. The deb and rpm install `git` for you; with the AppImage, install `git` yourself. The packages are not code-signed. It has been tried on Ubuntu 26.04 with GNOME; other desktops and the `.rpm` are untested. A Mac, a Windows PC and a Linux computer can share one cloud folder. [#cf1a99bb](https://github.com/Coprimal/dotlore/commit/cf1a99bb) [#62dd2f37](https://github.com/Coprimal/dotlore/commit/62dd2f37) [#c35f8efe](https://github.com/Coprimal/dotlore/commit/c35f8efe) [#d16276b1](https://github.com/Coprimal/dotlore/commit/d16276b1) [#afbd3819](https://github.com/Coprimal/dotlore/commit/afbd3819)
- **Linux app shell.** A tray icon, start at login, and the lock policy that locks sensitive files when the screen locks or the computer sleeps. On a desktop without tray icons, such as stock GNOME, Dotlore keeps syncing, and launching it again brings its window back. [#62dd2f37](https://github.com/Coprimal/dotlore/commit/62dd2f37) [#04603fc1](https://github.com/Coprimal/dotlore/commit/04603fc1) [#d0c90d5e](https://github.com/Coprimal/dotlore/commit/d0c90d5e) [#30ff26ae](https://github.com/Coprimal/dotlore/commit/30ff26ae)
- **Updates on Linux.** The AppImage updates itself in place and reopens. A `.deb` or `.rpm` install downloads the new package and asks for an administrator password. [#e27e557c](https://github.com/Coprimal/dotlore/commit/e27e557c) [#2e7b369a](https://github.com/Coprimal/dotlore/commit/2e7b369a)
- **Cloud folders on Linux.** Sync folders found in your home (Dropbox, OneDrive, Nextcloud, Syncthing's `~/Sync` and others) are suggested, and you can pick any other folder. Linux has no iCloud, so iCloud Drive is not offered. [#62dd2f37](https://github.com/Coprimal/dotlore/commit/62dd2f37) [#abda994b](https://github.com/Coprimal/dotlore/commit/abda994b)

### Sync

- **Files whose names differ only in letter case stay apart on a Mac.** `Notes.md` and `notes.md` can both exist on Linux, but not on a usual Mac disk. The Mac now lists the second name under Notices and does not write it, so one file no longer lands on top of the other, and nothing is deleted from your other computers. An edit made on the Mac to such a file waits until one of the two is renamed or deleted on the other computer, and is then kept beside it as `<name>.restored.<ext>` when the other version lands; for a sensitive file it is kept in the trash only. [#abaf8cbf](https://github.com/Coprimal/dotlore/commit/abaf8cbf) [#b57b83a3](https://github.com/Coprimal/dotlore/commit/b57b83a3)
- **The same edits are kept on Windows.** An edit to a file whose name collides with another by letter case is kept as a `.restored` copy there too. [#abaf8cbf](https://github.com/Coprimal/dotlore/commit/abaf8cbf) [#991e8cbd](https://github.com/Coprimal/dotlore/commit/991e8cbd)

### Desktop app

- **Wording follows Linux too.** On Linux the window says "this computer" and "your other computers" and shows Linux paths; on a Mac and a PC it reads as before. [#abda994b](https://github.com/Coprimal/dotlore/commit/abda994b)

## v0.13.0 (2026-12-12)

### Projects

- **Rename a project, on all your devices.** Right-click a project in the sidebar and choose "Rename…", or use the pencil button on its card. The name syncs to your other devices as a per-key setting (the higher generation wins), nothing in the cloud folder is rewritten, and an empty name goes back to the default. Agents keep their fixed names. [#170bbb2f](https://github.com/Coprimal/dotlore/commit/170bbb2f) [#406cb7ef](https://github.com/Coprimal/dotlore/commit/406cb7ef)
- **Choose a new folder for a project whose folder moved.** The "Folder missing" card in Errors now has "Choose new folder…": pick where the project went and syncing carries on under the same project, in one step instead of Unlink then Link. The old staging copy is moved to `recovery/`, never deleted. After the move Dotlore offers to rename the project to the new folder name. A file edited while the folder was missing becomes a whole-file conflict, and a file another device deleted meanwhile comes back. [#0afb69d9](https://github.com/Coprimal/dotlore/commit/0afb69d9) [#2228d9b1](https://github.com/Coprimal/dotlore/commit/2228d9b1)

## v0.12.0 (2026-12-04)

### Desktop app

- **Pin projects and agents to the top.** Right-click a project or agent in the sidebar and choose "Pin to top". Pinned rows stay at the top of their section, alphabetical within the pinned group, and show a pin you can click to unpin. The pins are kept on this Mac only. [#2ee91279](https://github.com/Coprimal/dotlore/commit/2ee91279)
- **A "Biggest things" view.** A new sidebar item lists your tracked projects, folders and files, largest first, so a heavy file that was tracked by mistake stands out. Files too large to sync are flagged. Right-click a folder or file to untrack it, or choose "Go to location". [#96655cef](https://github.com/Coprimal/dotlore/commit/96655cef)
- **The Trash row shows how many projects it holds.** A count sits at the right of "Trash", and reads 0 when it is empty. It updates when a project changes and after you lower the trash size limit in Settings. [#96655cef](https://github.com/Coprimal/dotlore/commit/96655cef) [#61b9482c](https://github.com/Coprimal/dotlore/commit/61b9482c)

## v0.11.0 (2026-12-03)

### Platform

- **Dotlore for Windows.** The same app now runs on Windows 11, as an x64 build and an ARM64 build. Download `Dotlore-windows-x64-setup.exe` or `Dotlore-windows-arm64-setup.exe` from the release; the installers are not signed with a Windows certificate, so SmartScreen asks once to confirm ("More info" → "Run anyway"). It needs Git for Windows. A Mac and a Windows PC sync through the same cloud folder (OneDrive or any folder your sync client keeps), and a project on both reads the same. [#0e49e2d5](https://github.com/Coprimal/dotlore/commit/0e49e2d5) [#3bb6ddc4](https://github.com/Coprimal/dotlore/commit/3bb6ddc4) [#926f492c](https://github.com/Coprimal/dotlore/commit/926f492c) [#58b1f065](https://github.com/Coprimal/dotlore/commit/58b1f065)
- **Windows app shell.** A native title bar, a system tray icon in place of the menu-bar item, start at login, and the lock policy that locks sensitive files when the screen locks or the PC sleeps. Updates download and run the new installer. [#926f492c](https://github.com/Coprimal/dotlore/commit/926f492c)

### Sync

- **Files stay the same across Mac and Windows.** Line endings are kept as written, and a script's executable bit survives a round trip: a file rewritten on Windows keeps its mode on the Mac. Sensitive files are encrypted the same way on both, and a Mac can read what a PC wrote and the other way round. [#cd12de41](https://github.com/Coprimal/dotlore/commit/cd12de41) [#c4a4da4d](https://github.com/Coprimal/dotlore/commit/c4a4da4d)
- **Names Windows cannot hold are reported, never deleted.** A file such as `CON.md` or `a:b.md`, a name that differs from another only by case, or a name that is not valid text is not written on a PC. It stays on your Mac and in the cloud, and shows under Notices on the PC with the reason. [#86eda7c2](https://github.com/Coprimal/dotlore/commit/86eda7c2) [#c4a4da4d](https://github.com/Coprimal/dotlore/commit/c4a4da4d)
- **The no-symlink and no-hang protections apply on Windows too.** A project folder is walked without following links or junctions, and a link planted in a cloud file or in a staging path is refused. [#cd12de41](https://github.com/Coprimal/dotlore/commit/cd12de41) [#b32e3362](https://github.com/Coprimal/dotlore/commit/b32e3362)

### Desktop app

- **Wording follows the computer.** On a PC the window says "this PC" and "your other PCs" and shows Windows paths such as `~\DotloreQA\...`; on a Mac it reads exactly as before. A separate Notices entry in the sidebar lists the names a PC cannot hold. [#677200ba](https://github.com/Coprimal/dotlore/commit/677200ba) [#c0014a72](https://github.com/Coprimal/dotlore/commit/c0014a72)

## v0.10.2 (2026-12-02)

### Sensitive files

- **Built-in sensitive patterns always apply.** The patterns Dotlore ships with (`.env`, `*.pem`, `*.key`, `.npmrc` and the others) now count whatever your list says, and Settings → Sensitive shows them locked. Your own lines only add to them, and a `!` line of yours cannot unmark them. A list changed on another Mac, or by anyone who can write to the cloud folder, can no longer unmark them either. A file you had unmarked by removing a built-in pattern is sensitive again. [#58a31c90](https://github.com/Coprimal/dotlore/commit/58a31c90)
- **Credential files are never synced.** `/.credentials.json`, `/auth.json` and `/.claude.json` at the top of a tracked folder, and Claude Code's `.claude.json` copies under `backups/`, are always left out, whatever the folder's never-list says. A never-list shortened on another Mac can no longer publish them. If you had removed `/auth.json` or `/.credentials.json` from a never-list on purpose, this Mac publishes a deletion of that file after the update, and your other Macs move their copy to the trash. [#58a31c90](https://github.com/Coprimal/dotlore/commit/58a31c90)
- **Credential files are left out in any letter case.** The rule above now ignores case, as macOS does: `/AUTH.json` or `/.Credentials.json` at the top of a tracked folder is left out too. If a project tracked such a file, this Mac stops syncing it and publishes a deletion, and your other Macs move their copy to the trash.
- **Removing a sensitive pattern needs an unlock on this Mac.** While Dotlore is locked, this Mac cannot remove a sensitive pattern, add a `!` exception or reorder the list: it says "Unlock Dotlore to change sensitive exceptions" (or "…to remove a sensitive pattern"), so unlock first. The built-in patterns always apply.
- **A new key or encryption off waits for your approval on each Mac.** When the cloud folder gets a new key, or encryption is turned off there, every Mac that did not make the change pauses sync. Settings → Encryption then offers "Unlock with the new password…" or "Turn encryption off on this Mac". A wrong password changes nothing. Before, each Mac followed such a change at once, so anyone who could write to the cloud folder could replace the key or turn encryption off. Every wipe with encryption on makes a new key, so after one, enter the new password on each other Mac.

### Sync

- **Staging never writes through symlinks.** Each project's private staging repo now sets `core.symlinks=false`, so a symbolic link from another Mac is checked out there as a plain file, and a sync cannot write or delete outside staging. [#58a31c90](https://github.com/Coprimal/dotlore/commit/58a31c90)
- **A named pipe or socket no longer hangs a sync.** A FIFO or a socket inside a tracked folder is skipped, and the cycle completes. [#58a31c90](https://github.com/Coprimal/dotlore/commit/58a31c90)
- **Cloud files are read with limits.** `manifest.json`, `device.json` and device name files in the cloud folder are read up to 64 KB and never through a symbolic link, and only regular files count as bundles. A planted file can no longer hang or flood a sync. [#58a31c90](https://github.com/Coprimal/dotlore/commit/58a31c90)

### Performance

- **A receive-only project costs almost nothing while idle.** An idle poll of a project that only receives now runs about 4 `git` commands for 35 projects instead of about 215, and the idle sync pass is about 67 % shorter. [#1739432b](https://github.com/Coprimal/dotlore/commit/1739432b)
- **The window stops redoing work every cycle.** The encryption prompt no longer polls, Trash and Sensitive reload only when something changed, and unchanged status is not pushed to the window again. [#66c4af6a](https://github.com/Coprimal/dotlore/commit/66c4af6a)

### Desktop app

- **A Content Security Policy for the window.** The window runs only Dotlore's own scripts and loads only its own styles, fonts and images.
- **Held changes are visible.** Incoming sensitive changes waiting for an unlock are shown in the footer and on the Sensitive page, and the menu-bar item explains what its dot means. [#b4da7d3e](https://github.com/Coprimal/dotlore/commit/b4da7d3e)
- **Readable errors.** Load errors say what failed instead of showing an empty list or a raw Rust message, and an error that belongs to no project is listed too. [#b4da7d3e](https://github.com/Coprimal/dotlore/commit/b4da7d3e)
- **Clicking a conflict reacts at once.** The selection switches in the same frame and the detail shows a placeholder until it has loaded. [#b4da7d3e](https://github.com/Coprimal/dotlore/commit/b4da7d3e)
- **A tooltip on every icon button, and clearer actions.** Buttons carry a tooltip that matches their label, file and change views are named apart, and the project name (slug) field and its wording are clearer. [#cd6ef50c](https://github.com/Coprimal/dotlore/commit/cd6ef50c)
- **Removing a project asks first.** Unlinking a project now confirms before it does anything. [#cd6ef50c](https://github.com/Coprimal/dotlore/commit/cd6ef50c)
- **Keyboard navigation.** The sidebar and the file tree work with the arrow keys, Settings tabs switch from the keyboard, and long names are truncated with their full name in a tooltip. [#2cd75785](https://github.com/Coprimal/dotlore/commit/2cd75785)
- **Marking a file as sensitive gives feedback, and can be undone.** [#2cd75785](https://github.com/Coprimal/dotlore/commit/2cd75785)
- **Dropdown menus inside dialogs work again.** Menus opened from a dialog take clicks, and the track mark no longer fades and makes rows jitter in the entry picker. [#ee78ebdb](https://github.com/Coprimal/dotlore/commit/ee78ebdb) [#4312f0cb](https://github.com/Coprimal/dotlore/commit/4312f0cb)

## v0.10.1 (2026-12-02)

### Sensitive files

- **Turning encryption on, or wiping cloud data, no longer resets what each project tracks.** A wipe used to rebuild every project from the default patterns, dropping the files and folders you had added by hand, the ones you had stopped tracking, and each project's own ignore list. Dotlore now keeps all three, and a Mac that rejoins the new cloud folder does the same for a project only it tracks. If 0.10.0 already reset your projects, add the lost entries again in each project. Files on disk were never touched. [#aad6a3b0](https://github.com/Coprimal/dotlore/commit/aad6a3b0)
- **Show or hide the password.** Every password field has a toggle to reveal what you typed. [#87cae15d](https://github.com/Coprimal/dotlore/commit/87cae15d)

### Desktop app

- **A footer icon when encryption is on.** The status bar shows a lock icon while sensitive files are encrypted. [#5f1c79af](https://github.com/Coprimal/dotlore/commit/5f1c79af)

## v0.10.0 (2026-12-02)

### Sensitive files

- **Encrypt sensitive files in the cloud with one password.** Files that match your sensitive patterns are encrypted before they enter the cloud folder; your files on disk stay readable. Dotlore asks once per cloud folder, and "Encrypt sensitive files" is the recommended answer. Any of your Macs can encrypt, and only the password can decrypt. A Mac on 0.9.10 or older cannot read an encrypted cloud folder, so update Dotlore on every Mac first. [#0961f113](https://github.com/Coprimal/dotlore/commit/0961f113) [#23ba7d35](https://github.com/Coprimal/dotlore/commit/23ba7d35) [#b25842f5](https://github.com/Coprimal/dotlore/commit/b25842f5) [#7f91aee0](https://github.com/Coprimal/dotlore/commit/7f91aee0) [#48070105](https://github.com/Coprimal/dotlore/commit/48070105)
- **Locked Dotlore keeps syncing everything else.** While Dotlore is locked, incoming sensitive changes wait ("Waiting for unlock") and are applied once you unlock; all other files keep syncing. Choose when it locks again in Settings → Encryption: when the app quits, on screen lock or sleep, or after a set idle time. [#650938db](https://github.com/Coprimal/dotlore/commit/650938db) [#23ba7d35](https://github.com/Coprimal/dotlore/commit/23ba7d35) [#b25842f5](https://github.com/Coprimal/dotlore/commit/b25842f5)
- **A Sensitive page in the sidebar.** All sensitive files of every project in one tree, with an unlock dialog and locked previews. [#10794464](https://github.com/Coprimal/dotlore/commit/10794464) [#b25842f5](https://github.com/Coprimal/dotlore/commit/b25842f5) [#7f91aee0](https://github.com/Coprimal/dotlore/commit/7f91aee0)

### Desktop app

- **A guided first run.** New installs get an onboarding flow and a short tour of the window on demo data; replay it from Settings → General → "Show the tour again". [#946742b9](https://github.com/Coprimal/dotlore/commit/946742b9) [#e3d1ba9d](https://github.com/Coprimal/dotlore/commit/e3d1ba9d)

## v0.9.10 (2026-12-01)

### Sync

- **"Wipe cloud data" now sticks.** After a wipe, Dotlore starts a fresh cloud folder `<cloud>/dotlore/e-<id>/`, so a Mac that missed the wipe joins it instead of bringing the old data back. The first Mac to see the new folder rejoins it, keeping its recovery copies. Update Dotlore on every Mac first: versions 0.9.9 and older do not see the new folder and keep writing the old layout. [#337560c9](https://github.com/Coprimal/dotlore/commit/337560c9) [#5e045934](https://github.com/Coprimal/dotlore/commit/5e045934)

## v0.9.9 (2026-11-30)

### Projects

- **Relinking a project only this Mac had published restores its files.** After you unlink a project and link it again, Dotlore rebuilds it from this Mac's own bundles in the cloud folder, even when no other Mac has synced it. [#f799abf6](https://github.com/Coprimal/dotlore/commit/f799abf6)

### Desktop app

- **Login Items shows Dotlore by name.** With start at login on, System Settings › General › Login Items & Extensions now lists Dotlore instead of the developer's name. An existing start-at-login setting is updated the next time the app starts, with no need to turn it off and on. [#c54ca5bb](https://github.com/Coprimal/dotlore/commit/c54ca5bb)

## v0.9.8 (2026-11-29)

### Sync

- **A file that iCloud evicted from this Mac is no longer published as deleted.** When iCloud Drive offloads a file to save space, Dotlore keeps it as it was instead of treating the missing local copy as a deletion and syncing that to your other Macs. [#2ecbe244](https://github.com/Coprimal/dotlore/commit/2ecbe244)
- **Idle projects cost far less CPU and disk.** A cycle skips the git work and the file scan for a project with no changes, the mirror pass is cheaper, the tracked counts reload only for projects that changed, and the periodic checks of different projects are staggered instead of landing together. [#994fffa1](https://github.com/Coprimal/dotlore/commit/994fffa1) [#d8de4955](https://github.com/Coprimal/dotlore/commit/d8de4955) [#ae637a51](https://github.com/Coprimal/dotlore/commit/ae637a51) [#c1e5cacf](https://github.com/Coprimal/dotlore/commit/c1e5cacf) [#08f314dd](https://github.com/Coprimal/dotlore/commit/08f314dd) [#63d567a3](https://github.com/Coprimal/dotlore/commit/63d567a3)

### Platform

- **Install with Homebrew.** `brew install --cask coprimal/tap/dotlore` installs the latest release; the cask is updated after each release. [#9041fcd1](https://github.com/Coprimal/dotlore/commit/9041fcd1)

## v0.9.7 (2026-11-18)

### Platform

- **Dotlore moved to the Coprimal organization.** The source is now at `github.com/Coprimal/dotlore` and the website at `dotlore.coprimal.dev`; the old addresses redirect there. This version checks for updates at the new repository, and older versions keep receiving updates through GitHub's redirect, so nothing needs to be done. The About panel and the website now name Coprimal as the author. [#48486cbb](https://github.com/Coprimal/dotlore/commit/48486cbb) [#82f6c3e6](https://github.com/Coprimal/dotlore/commit/82f6c3e6)

## v0.9.6 (2026-11-11)

### Desktop app

- **The menu bar icon shows a badge when an update is available.** You can see a new version is waiting without opening the app or the menu. [#3e2211d3](https://github.com/dinhanhthi/dotlore/commit/3e2211d3)

## v0.9.5 (2026-11-06)

### Sync

- **Claude and Codex memory now syncs between your Macs.** Each Claude project's `memory/` folder under `~/.claude/projects/`, plus `agent-memory/` and Codex's `memories/`, is tracked; session transcripts stay out. Projects already added pick this up on their next cycle after the update, with no action needed. A folder holding a sensitive file is skipped, and dropping a line from a catalog in Settings opts out of it. Update Dotlore on every Mac: an older version does not read the new lines. [#73eb9687](https://github.com/dinhanhthi/dotlore/commit/73eb9687)

## v0.9.4 (2026-11-02)

### Platform

- **Releases are now built, signed and notarized on the maintainer's Mac.** The app is unchanged; this release is the first one published by `scripts/release-local.sh` instead of GitHub Actions, with the same universal `.dmg`, updater files and `latest.json`. [#7774ea56](https://github.com/dinhanhthi/dotlore/commit/7774ea56) [#5fe16640](https://github.com/dinhanhthi/dotlore/commit/5fe16640)

## v0.9.3 (2026-11-02)

### Projects

- **Unlink a project from this Mac and keep it on Dotlore.** Right-click a project in the sidebar, or open its More menu, and choose "Unlink": syncing stops, the folder and the cloud copy stay as they are, and the project returns to the list as unlinked so you can link it to a folder again later. [#7ed92c13](https://github.com/dinhanhthi/dotlore/commit/7ed92c13) [#13fcbe02](https://github.com/dinhanhthi/dotlore/commit/13fcbe02)
- **"Remove" now also hides the project on this Mac.** Before, removing a synced project only unlinked it and it came straight back in the sidebar; now it is hidden on this Mac, while its cloud copy and your other Macs are untouched. Add a folder with the same name to bring it back. [#7ed92c13](https://github.com/dinhanhthi/dotlore/commit/7ed92c13)
- **A project whose folder was moved or deleted offers "Unlink" and "Remove from Dotlore".** The "Folder missing" card now has both buttons (Remove asks first) and says to unlink and link again from the new location if the folder moved. [#60a20f0b](https://github.com/dinhanhthi/dotlore/commit/60a20f0b)

## v0.9.2 (2026-10-17)

### Sync

- **A restored file now survives a Mac that was offline for both the delete and the restore.** Before, that Mac could delete the restored file on reconnect and still report Synced; it now takes the restore. Macs already hit by this recover on their next cycle. [#93606366](https://github.com/dinhanhthi/dotlore/commit/93606366)
- **When one Mac deletes a file and another restores it, the later action wins.** A tie within 5 seconds keeps the file, and an edit still beats a delete. A delete counts from when Dotlore sees it, so a file deleted while Dotlore is not running counts from the next launch. Update Dotlore on every Mac before relying on it: an older version can still let an older delete win. [#15c44c07](https://github.com/dinhanhthi/dotlore/commit/15c44c07)

### Trash

- **Files you delete yourself on this Mac are kept in the Trash too.** The copy is the file as it was at the last sync, and files left out by an ignore list, a sensitive pattern or the size limit are not copied because they are still on disk. [#0a5aaab9](https://github.com/dinhanhthi/dotlore/commit/0a5aaab9)

### History

- **Restore an earlier version of a file, or a file that was deleted.** Right-click a file and choose "History…" to preview its versions and restore one with Replace or Keep both, or open a project's More menu and choose "Deleted files…". The history is kept on this Mac only. [#0a5aaab9](https://github.com/dinhanhthi/dotlore/commit/0a5aaab9) [#3cb2ab19](https://github.com/dinhanhthi/dotlore/commit/3cb2ab19) [#1007b056](https://github.com/dinhanhthi/dotlore/commit/1007b056)

## v0.9.1 (2026-10-16)

### Projects

- **A project's ignore list can re-include a path the global never-list ignores.** A `!` line in "Ignore list…" syncs a never-listed path for that project only; name the ignored entry itself (`!/plans/`), since a file inside an ignored folder cannot be re-included on its own. Sensitive files never sync this way, including from a list synced from another Mac: files matching Settings → sensitive patterns, and `.credentials.json`, `auth.json`, `.claude.json` and its `.claude.json.*` copies at any depth. The file tree and the include-list picker no longer show such a file as synced. Update Dotlore on every Mac before using `!` lines. [#8e941320](https://github.com/dinhanhthi/dotlore/commit/8e941320)

## v0.9.0 (2026-10-16)

### Projects

- **A per-project ignore list.** "Ignore list…" in a project's More menu adds entries that apply to that project only, on top of the global never-list. The list syncs with the project; matching files are untracked, not deleted, and the global Apply leaves it alone. It can only add ignores, so a `!` line is rejected and one arriving from another Mac is dropped. Update Dotlore on every Mac before using it: older versions do not read the project list. [#c2362c02](https://github.com/dinhanhthi/dotlore/commit/c2362c02)

## v0.8.2 (2026-10-16)

### Sidebar & tree

- **An empty folder under a tracked folder shows as tracked in the include-list picker.** A new folder inside `docs/` is covered by the `docs/` entry, so it no longer looks untracked or needs ticking by hand; folders you untracked or that the ignore list excludes still show as untracked. [#894365db](https://github.com/dinhanhthi/dotlore/commit/894365db)

## v0.8.1 (2026-10-15)

### Desktop app

- **Closing the window frees its memory.** The window is now destroyed on close and rebuilt from the menu bar or Dock, so the WebKit content process (about 170 MB) no longer stays alive while only the menu-bar item is in use. Closing with unsaved Result edits in the resolver still asks first, and Settings from the menu bar still opens after a rebuild. [#d4875622](https://github.com/dinhanhthi/dotlore/commit/d4875622)
- **Settings sections are separated by thin dividers.** [#ddb1036c](https://github.com/dinhanhthi/dotlore/commit/ddb1036c)

### Conflicts

- **Smaller device label and project badge in the expanded resolver.** [#5e82db95](https://github.com/dinhanhthi/dotlore/commit/5e82db95)

## v0.8.0 (2026-10-14)

### Trash

- **Local trash for every live file a sync deletes or overwrites.** Nothing a sync removes is lost: a copy is kept under the app data folder. [#a9277562](https://github.com/dinhanhthi/dotlore/commit/a9277562)
- **Trash view with preview, restore, delete and empty.** Browse trashed files in a tree, search it, preview a file and restore it, or use Keep both to restore next to the live file; Keep both keeps the live file's permissions. [#426ce3a0](https://github.com/dinhanhthi/dotlore/commit/426ce3a0) [#be3eeabd](https://github.com/dinhanhthi/dotlore/commit/be3eeabd) [#82ae49fc](https://github.com/dinhanhthi/dotlore/commit/82ae49fc) [#4761117c](https://github.com/dinhanhthi/dotlore/commit/4761117c) [#c22f07dd](https://github.com/dinhanhthi/dotlore/commit/c22f07dd)
- **Trash size limit and age-based emptying.** A new setting caps the trash (floor 100 MB, oldest items pruned first), and the empty trash menu can delete items older than a chosen age. [#fee6f547](https://github.com/dinhanhthi/dotlore/commit/fee6f547) [#ebf54deb](https://github.com/dinhanhthi/dotlore/commit/ebf54deb)

### Desktop app

- **Views refresh after each sync.** [#c22f07dd](https://github.com/dinhanhthi/dotlore/commit/c22f07dd)

## v0.7.5 (2026-10-11)

### Sidebar & tree

- **Mark a file as sensitive from its context menu.** Right-click a file in the tree to add it to the sensitive patterns without opening Settings. [#f24574da](https://github.com/dinhanhthi/dotlore/commit/f24574da)

### Desktop app

- **The app data folder button in Settings is larger and secondary.** [#23d17b3d](https://github.com/dinhanhthi/dotlore/commit/23d17b3d)

## v0.7.4 (2026-10-08)

### Desktop app

- **Sensitive files are purple instead of yellow.** Secret file names and the key icon no longer share the conflict color. [#df5598e4](https://github.com/dinhanhthi/dotlore/commit/df5598e4)

## v0.7.3 (2026-10-08)

### Conflicts

- **Conflict versions are named by device, and the resolver closes when the conflict is resolved elsewhere.** The resolver labels each version with the device that produced it, and no longer stays open on a conflict another Mac already settled. [#33293a74](https://github.com/dinhanhthi/dotlore/commit/33293a74)

### Sync

- **A reconcile conflict no longer takes the published target offline.** The live published copy stays in place while the conflict is being resolved. [#d4985821](https://github.com/dinhanhthi/dotlore/commit/d4985821)

## v0.7.2 (2026-10-08)

### Desktop app

- **GitHub and changelog buttons in the title bar.** Quick links to the repository and the release notes. [#325d1d58](https://github.com/dinhanhthi/dotlore/commit/325d1d58)
- **The updater shows the current version when you are up to date.** [#e9f393d2](https://github.com/dinhanhthi/dotlore/commit/e9f393d2)

## v0.7.1 (2026-10-08)

### Conflicts

- **A conflict now shows this machine's version on its own side.** [#3386f3ca](https://github.com/dinhanhthi/dotlore/commit/3386f3ca)

## v0.7.0 (2026-10-06)

### Conflicts

- **Keep every conflicted copy from one side.** The context menu on a file, a folder, or a project offers "Keep all from this machine" and "Keep all from cloud" — one item per device when several have published. A confirmation names what will be discarded before anything is resolved. [#bfb6bf26](https://github.com/dinhanhthi/dotlore/commit/bfb6bf26) [#da353f49](https://github.com/dinhanhthi/dotlore/commit/da353f49)

### Sidebar & tree

- **The project's total size uses the same color ramp as individual files.** The footer total turns notice, heavy, warning, or danger as it grows. [#34e89351](https://github.com/dinhanhthi/dotlore/commit/34e89351)
- **The sensitive-files toggle now sits in the tree footer, beside the size filter.** [#34e89351](https://github.com/dinhanhthi/dotlore/commit/34e89351)
- **Removing an unlinked cloud project hides it on this Mac.** The cloud copy stays; linking the project again brings the row back. [#905681f0](https://github.com/dinhanhthi/dotlore/commit/905681f0)

## v0.6.0 (2026-09-28)

### Settings

- Global settings — patterns, ignore defaults, size limits — now sync between your Macs through the cloud, the same way projects do. [#17ee9cc5](https://github.com/dinhanhthi/dotlore/commit/17ee9cc5)
- Editing a pattern catalog now applies it to your current projects and agents immediately, not only to roots added afterward. [#bc431579](https://github.com/dinhanhthi/dotlore/commit/bc431579)
- The pattern catalog dropdown no longer grows past the window; it now scrolls. [#1151a116](https://github.com/dinhanhthi/dotlore/commit/1151a116)
- Dropped the scrollbar track in Settings, keeping only the thumb. [#385a9172](https://github.com/dinhanhthi/dotlore/commit/385a9172)

### Sidebar & tree

- The file tree can now be filtered by file size. [#396cb9ee](https://github.com/dinhanhthi/dotlore/commit/396cb9ee)
- Fixed a duplicate size shown in the file tree header. [#dc30cdc5](https://github.com/dinhanhthi/dotlore/commit/dc30cdc5)

### Sync

- Cold start is faster, and each root now reports as it finishes instead of waiting for the whole cycle. [#33630119](https://github.com/dinhanhthi/dotlore/commit/33630119)

## v0.5.2 (2026-09-27)

### Sidebar & tree

- Roots with no tracked files are dimmed in the sidebar, so an empty project reads at a glance. [#3c6d16aa](https://github.com/dinhanhthi/dotlore/commit/3c6d16aa)
- File sizes in the tree are colored on a ramp starting at 1 MB, making large files stand out. [#2afd1377](https://github.com/dinhanhthi/dotlore/commit/2afd1377)
- The tree header shows the project's total size. [#3967631d](https://github.com/dinhanhthi/dotlore/commit/3967631d)

### Settings

- The never-list is now applied retroactively to a project's current roots, not only to new ones added afterward. [#3967631d](https://github.com/dinhanhthi/dotlore/commit/3967631d)

### Footer

- Fixed tracked file totals in the footer going stale after a sync cycle; they now refresh each time. [#2a53470c](https://github.com/dinhanhthi/dotlore/commit/2a53470c)

## v0.5.1 (2026-09-27)

### Sync

- Fixed the cold-start freeze: the sync daemon held one lock across every project for its first cycle, so clicking anywhere could hang for up to ~30s with no indication why. The lock is now released between projects, and the footer shows "Syncing…" while a cycle is running. [#2ffc5494](https://github.com/dinhanhthi/dotlore/commit/2ffc5494)

## v0.5.0 (2026-09-27)

### Desktop app

- The menu-bar status item now includes Settings, Check for Updates, and About rows, each with an app-icon alert badge to highlight them. [#8ca89b60](https://github.com/dinhanhthi/dotlore/commit/8ca89b60)

## v0.4.0 (2026-09-27)

### Sync

- Settings → Sync now shows this Mac's name, editable in place, and lists every device that has synced a project — with its project count and last-sync time. [#1389ec8e](https://github.com/dinhanhthi/dotlore/commit/1389ec8e)

### Sidebar & picker

- The link button shows a spinner while linking a project to a local folder. [#b14aeee3](https://github.com/dinhanhthi/dotlore/commit/b14aeee3)

## v0.3.1 (2026-09-27)

### Desktop app

- Closing the window hides the Dock icon and leaves only the menu-bar item; opening the window brings the Dock icon back. [#ad6521c7](https://github.com/dinhanhthi/dotlore/commit/ad6521c7)
- The menu-bar icon shows an amber dot while a project has conflicts, and a red dot when sync has stopped or git is missing. A quiet or merely busy state stays unmarked. [#b3017d74](https://github.com/dinhanhthi/dotlore/commit/b3017d74)

### Sensitive data

- Sensitive files are marked with a key icon, leaving the warning triangle for conflicts. [#edbca586](https://github.com/dinhanhthi/dotlore/commit/edbca586)

## v0.3.0 (2026-09-26)

### Sensitive data

- Entries that look sensitive — private keys, secrets, credentials — are classified and flagged in the file tree, with the patterns editable in Settings and a mark plus one confirmation dialog in the picker before they're tracked. [#925fa223](https://github.com/dinhanhthi/dotlore/commit/925fa223) [#e6d86dae](https://github.com/dinhanhthi/dotlore/commit/e6d86dae) [#c2ad86ab](https://github.com/dinhanhthi/dotlore/commit/c2ad86ab)

### Errors

- A dedicated Errors view lists every root whose sync has stopped, with a plain-language cause, a suggested remedy, and a Recover action that rebuilds a damaged local copy from the cloud. [#fb1e70c3](https://github.com/dinhanhthi/dotlore/commit/fb1e70c3)

### Conflicts

- A GitKraken-style resolver: a live chunk counter, keep-mine/keep-theirs quick-resolve, synced scrolling between panes, a chunk toggle gutter with decorated results, a full-window mode, and a leave guard so an in-progress resolution isn't lost. [#6f31ef08](https://github.com/dinhanhthi/dotlore/commit/6f31ef08) [#82a85a50](https://github.com/dinhanhthi/dotlore/commit/82a85a50) [#e6f40f3c](https://github.com/dinhanhthi/dotlore/commit/e6f40f3c) [#578b52a6](https://github.com/dinhanhthi/dotlore/commit/578b52a6) [#e0fb630e](https://github.com/dinhanhthi/dotlore/commit/e0fb630e)
- The resolver shows a spinner while a resolution is being applied. [#02f46250](https://github.com/dinhanhthi/dotlore/commit/02f46250)
- Untracked paths no longer inflate a project's conflict count. [#57e981c2](https://github.com/dinhanhthi/dotlore/commit/57e981c2)

### Cloud

- Every mounted `CloudStorage` provider is detected as a candidate cloud folder, not just the well-known ones. [#4e9b49fc](https://github.com/dinhanhthi/dotlore/commit/4e9b49fc)
- The footer shows cloud upload status, and ignores unlinked cloud projects when reporting sync state. [#81b33e73](https://github.com/dinhanhthi/dotlore/commit/81b33e73) [#0919f551](https://github.com/dinhanhthi/dotlore/commit/0919f551)

### Editor

- The file viewer syntax-highlights code instead of showing plain text. [#359c2165](https://github.com/dinhanhthi/dotlore/commit/359c2165)
- Spinning icons no longer wobble off-center while rotating — the earlier centering fix didn't hold on a 15px root font size. [#c538209e](https://github.com/dinhanhthi/dotlore/commit/c538209e)

### Sidebar & picker

- The picker shows the total size of staged tracks and badges folders that already contain tracked items. [#0d5d0d72](https://github.com/dinhanhthi/dotlore/commit/0d5d0d72) [#a40467fb](https://github.com/dinhanhthi/dotlore/commit/a40467fb)
- The footer shows linked vs. total root count, and the vague "Pending" status is now a spinner with a specific reason. [#5c546dab](https://github.com/dinhanhthi/dotlore/commit/5c546dab) [#0ef97f8e](https://github.com/dinhanhthi/dotlore/commit/0ef97f8e)
- The sidebar and footer stay in a loading state until roots are actually listed, instead of flashing an empty state first. [#6ac384b5](https://github.com/dinhanhthi/dotlore/commit/6ac384b5)

### Settings & about

- Settings can show and open the app's data folder, and the title bar can open the Dotlore cloud folder directly. [#766e8f3e](https://github.com/dinhanhthi/dotlore/commit/766e8f3e) [#c1693dd2](https://github.com/dinhanhthi/dotlore/commit/c1693dd2)
- The About panel credits an author line under the GitHub link. [#7ca96bcc](https://github.com/dinhanhthi/dotlore/commit/7ca96bcc)

### Desktop app

- Dialogs are confined to the app body instead of escaping it. [#a92bb06b](https://github.com/dinhanhthi/dotlore/commit/a92bb06b)
- The onboarding "no runtime" error no longer shows before a folder has been chosen. [#4dfcf5a2](https://github.com/dinhanhthi/dotlore/commit/4dfcf5a2)
- The cloud upload probe drains its autoreleased objects instead of leaking them. [#3fddcbd6](https://github.com/dinhanhthi/dotlore/commit/3fddcbd6)

### Platform

- Dev builds shrink their macOS artifacts, and the shared Cargo build cache is documented for new projects. [#96347802](https://github.com/dinhanhthi/dotlore/commit/96347802)

## v0.2.1 (2026-09-23)

### Sync

- A root whose cloud folder lost its bundles (a Google account signed out and reconnected, say) is republished in full instead of silently going stale. [#3c90ce72](https://github.com/dinhanhthi/dotlore/commit/3c90ce72)

### Sidebar

- Removing a root now runs as a background task instead of freezing the window, and the row's status no longer keeps a stale conflict count once it is unlinked. [#5436d20a](https://github.com/dinhanhthi/dotlore/commit/5436d20a) [#6214c51e](https://github.com/dinhanhthi/dotlore/commit/6214c51e) [#c03db188](https://github.com/dinhanhthi/dotlore/commit/c03db188)
- Untracking a folder that only holds explicit entries removes all of them instead of leaving some behind. [#2dc6376f](https://github.com/dinhanhthi/dotlore/commit/2dc6376f)

### Settings

- Cloud folder and size limits moved out of General into their own Sync tab. [#8ce78ec8](https://github.com/dinhanhthi/dotlore/commit/8ce78ec8)
- Choosing a cloud folder now waits for a "Use this folder" button instead of applying as soon as an option is picked. A long path is shown shortened from the middle with a button to reveal it in Finder, and Cancel backs out without changing anything. [#503e75b9](https://github.com/dinhanhthi/dotlore/commit/503e75b9) [#ac5c1aab](https://github.com/dinhanhthi/dotlore/commit/ac5c1aab) [#84ec3bf6](https://github.com/dinhanhthi/dotlore/commit/84ec3bf6)

### Desktop app

- A background write refused because another one was already running was mistaken for a successful empty result, so linking, removing, or wiping could silently skip their refresh. Fixed. [#2bd0e155](https://github.com/dinhanhthi/dotlore/commit/2bd0e155)
- The updater checks every 6 hours and shows an available update in the tray menu and the title bar. [#ebd1754d](https://github.com/dinhanhthi/dotlore/commit/ebd1754d)

### Platform

- The dev reset script also clears add-reservations and the bundle's cached, preference, and saved-state files, so a reset actually starts clean. [#fed55343](https://github.com/dinhanhthi/dotlore/commit/fed55343) [#8d578677](https://github.com/dinhanhthi/dotlore/commit/8d578677)

## v0.2.0 (2026-09-23)

### Conflicts

- A dedicated Conflicts view, reachable from the sidebar and the footer status, lists every unresolved conflict across projects. [#85f007b9](https://github.com/dinhanhthi/dotlore/commit/85f007b9) [#01d9d0a3](https://github.com/dinhanhthi/dotlore/commit/01d9d0a3)
- A collapsed sidebar section header flags conflicts inside it, so they are never hidden by collapsing the list. [#235de343](https://github.com/dinhanhthi/dotlore/commit/235de343)
- The two sides of a conflict are labeled "on this Mac" and "from cloud", with a vertical divider between them and the conflict status colour tinting the icons. [#e91d89c7](https://github.com/dinhanhthi/dotlore/commit/e91d89c7) [#42f1fb81](https://github.com/dinhanhthi/dotlore/commit/42f1fb81) [#022997a1](https://github.com/dinhanhthi/dotlore/commit/022997a1) [#88130dc4](https://github.com/dinhanhthi/dotlore/commit/88130dc4)

### Settings

- A "Wipe cloud data" button in Settings, behind a confirm dialog, clears the cloud folder and re-seeds every root. [#bdaa1e0d](https://github.com/dinhanhthi/dotlore/commit/bdaa1e0d) [#df0f9e55](https://github.com/dinhanhthi/dotlore/commit/df0f9e55) [#bd05db67](https://github.com/dinhanhthi/dotlore/commit/bd05db67) [#fde915e5](https://github.com/dinhanhthi/dotlore/commit/fde915e5) [#2316b327](https://github.com/dinhanhthi/dotlore/commit/2316b327)
- The cloud folder is picked through a provider and account dropdown instead of a raw path. [#a2f4f3e7](https://github.com/dinhanhthi/dotlore/commit/a2f4f3e7)
- Seed list controls sit on one compact row with the hint below. [#9f4ba5ae](https://github.com/dinhanhthi/dotlore/commit/9f4ba5ae)
- Default seed patterns for agents were trimmed down. [#3c07839a](https://github.com/dinhanhthi/dotlore/commit/3c07839a) [#224f5d0a](https://github.com/dinhanhthi/dotlore/commit/224f5d0a)

### Desktop app

- Wipe, provider switch, agent import, and other slow writes now run as footer tasks instead of freezing the window. [#3891cc98](https://github.com/dinhanhthi/dotlore/commit/3891cc98) [#2316b327](https://github.com/dinhanhthi/dotlore/commit/2316b327)
- Dropdowns close as soon as an item is picked. [#913a7e50](https://github.com/dinhanhthi/dotlore/commit/913a7e50)
- Spinning icons stay centered while rotating. [#e1a22252](https://github.com/dinhanhthi/dotlore/commit/e1a22252)
- Dark-mode editor background and text colours are softer. [#15427d35](https://github.com/dinhanhthi/dotlore/commit/15427d35)
- The Dock icon is drawn from an Icon Composer document. [#089657d8](https://github.com/dinhanhthi/dotlore/commit/089657d8) [#55362da1](https://github.com/dinhanhthi/dotlore/commit/55362da1)

### Platform

- A dev run gets its own state directory. [#1132822c](https://github.com/dinhanhthi/dotlore/commit/1132822c)

## v0.1.0 (2026-09-22)

First release. Dotlore tracks the AI-agent config your projects git-ignore and syncs it between your own Macs through a cloud folder you already sync.

### Sync

- Sync through a folder path — iCloud Drive or Google Drive desktop — never a cloud API.
- Each Mac publishes its own immutable git bundle under `<cloud>/dotlore/<slug>/devices/<device-id>/`; nothing in the cloud folder is rewritten or deleted, and two devices never write the same cloud file.
- Incoming bundles are fetched and merged by the system `git`, so non-overlapping edits merge on their own.
- A background daemon watches tracked roots and polls every 30 s; a burst of saves collapses into one cycle, and session logs and caches are filtered out before they wake it.
- Overlapping edits resolve deterministically: the newer commit wins on every device, and the loser's bytes stay beside it as `<stem>.conflict-<device>-<blob>.<ext>`. No conflict marker is ever written into a live file, and all devices converge on the same tree.
- Binary conflicts are resolved by choosing one side instead of merging bytes.

### Projects

- A project is a folder with a committed include-list (`.dotloreproject`); `CLAUDE.md`, `.claude/`, `.agents/`, and `docs/` are entries inside it, not roots of their own.
- Files stay where they are — never moved, never symlinked, never added to your project's git history.
- Every project gets a private staging git repo under `~/Library/Application Support/dotlore/`.
- Entries are tracked and untracked from the file tree, including nested paths.
- Seed lists ship per agent (Claude Code, Codex, Cursor, Gemini, OpenCode, Continue, Junie, Kiro, Roo, Cline, Windsurf) and per project; both are editable in Settings.
- A never-list (`.dotloreignore`) keeps paths out of a project's sync.
- Size limits of 50 MB per file and 200 MB per seed folder, both configurable.
- An agent home such as `~/.claude` syncs as a root of its own, and agent homes already installed on the Mac can be imported into the sidebar in one step.
- A project folder that moved or went missing is flagged in the sidebar, and sync resumes on its own once the folder is back at its path.

### Desktop app

- One three-column window: sidebar, file tree, and viewer/conflict resolver.
- A menu-bar status item shows sync state and offers Open Dotlore, Sync Now, and Quit Dotlore.
- File preview with syntax highlighting for JSON, Markdown, and YAML, a word-wrap toggle, and Reveal in Finder.
- Side-by-side conflict resolver with Keep LIVE / Keep OTHER and previous/next conflict navigation.
- Settings for the cloud folder, seed lists, pattern catalogs, never-list, and size limits, plus Start at login.
- First run picks the cloud folder inside iCloud Drive or Google Drive; Dotlore creates its own `dotlore/` subfolder there.
- Start at login installs a macOS LaunchAgent, and a second copy on the same home exits quietly instead of opening a duplicate window.
- Check for Updates… in the app menu, plus a silent check at launch: a signed update is offered in a dialog, downloaded and installed, and the app restarts into it.
- Failures surface as toasts, and sync refuses to run when the system `git` is missing, pointing at `xcode-select --install`.

### Platform

- macOS (desktop window plus menu-bar item) is the current priority; Windows and Linux are coming soon.
- Rust engine in `src-tauri/` driving the system `git` binary; React 19, TypeScript, Tailwind CSS v4, and CodeMirror 6 in `src/`.

### Out of scope

- Encryption at rest, direct cloud APIs, and syncing session logs or caches. The threat model is "not in the project's git", not "hide from the cloud provider".
