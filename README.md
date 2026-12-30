<div align="center">
  <img src="assets/logo_256.png" width="80" alt="Dotlore logo" />
  <h1>Dotlore</h1>
  <p>Sync your AI stuff and keep it away from your main codebase.</p>
  <p>
    <a href="https://github.com/Coprimal/dotlore/releases/latest/download/Dotlore-universal.dmg">Download for macOS</a> ·
    <a href="https://github.com/Coprimal/dotlore/releases/latest/download/Dotlore-windows-x64-setup.exe">Windows x64</a> ·
    <a href="https://github.com/Coprimal/dotlore/releases/latest/download/Dotlore-windows-arm64-setup.exe">Windows ARM64</a> ·
    <a href="https://github.com/Coprimal/dotlore/releases/latest/download/Dotlore-linux-x86_64.AppImage">Linux AppImage</a> ·
    <a href="https://github.com/Coprimal/dotlore/releases/latest/download/Dotlore-linux-x86_64.deb">Linux .deb</a> ·
    <a href="https://github.com/Coprimal/dotlore/releases/latest/download/Dotlore-linux-x86_64.rpm">Linux .rpm</a> ·
    <a href="https://dotlore.coprimal.dev">Website</a> ·
    <a href="https://www.youtube.com/watch?v=WACPvu10plc">Intro video</a> ·
    <a href="https://github.com/Coprimal/dotlore">GitHub</a> ·
    <a href="https://github.com/Coprimal/dotlore/releases">Releases</a> ·
    <a href="CONTRIBUTING.md">Contributing</a>
  </p>
</div>

> [!NOTE]
> Runs on **macOS** (universal: Apple silicon and Intel), **Windows 11** (x64 and ARM64) and **Linux** (x86_64 and aarch64). See [macOS, Windows and Linux](#-macos-windows-and-linux) for what differs.

<img src="assets/screenshot.png" width="100%" alt="Screenshot" />

Dotlore syncs the AI-agent config your projects git-ignore (`.claude/`, `CLAUDE.md`, `.agents/`, `docs/`, `~/.claude`) between your own computers. Files stay where they are: nothing is moved, symlinked, or added to your project's git history.

## 📦 Install

**macOS:** download the [universal DMG](https://github.com/Coprimal/dotlore/releases/latest/download/Dotlore-universal.dmg) and drag Dotlore to `/Applications`, or install it with [Homebrew](https://brew.sh):

```sh
brew install --cask coprimal/tap/dotlore
```

**Windows 11:** install [Git for Windows](https://git-scm.com/download/win) first (Dotlore needs `git`), then run the installer for your PC: [x64](https://github.com/Coprimal/dotlore/releases/latest/download/Dotlore-windows-x64-setup.exe) or [ARM64](https://github.com/Coprimal/dotlore/releases/latest/download/Dotlore-windows-arm64-setup.exe).

- The installer is not code-signed, so SmartScreen warns on first run: choose "More info" → "Run anyway".
- It installs for your user only, in `%LOCALAPPDATA%\Dotlore`, with no admin rights. A silent install (`/S`) also creates a desktop shortcut, which the uninstaller removes.
- The uninstaller's "Delete the application data" option also removes Dotlore's state in `%LOCALAPPDATA%\dev.dinhanhthi.dotlore`.

**Linux:** for desktops with GTK 3 and WebKitGTK 4.1 (Ubuntu 22.04+, Debian 12+, Fedora 39+). Pick one package of the release.

- [AppImage](https://github.com/Coprimal/dotlore/releases/latest/download/Dotlore-linux-x86_64.AppImage): install `git` yourself, then `chmod +x Dotlore-linux-x86_64.AppImage` and run it.
- [deb](https://github.com/Coprimal/dotlore/releases/latest/download/Dotlore-linux-x86_64.deb): `sudo apt install ./Dotlore-linux-x86_64.deb` (installs `git` too).
- [rpm](https://github.com/Coprimal/dotlore/releases/latest/download/Dotlore-linux-x86_64.rpm): `sudo dnf install ./Dotlore-linux-x86_64.rpm` (installs `git` too).

Good to know:

- These are x86_64 packages. The aarch64 ones are named `Dotlore-linux-aarch64.*`.
- The packages are not code-signed.
- Updates: the AppImage is updated in place from the in-app prompt. A deb or rpm install downloads the new package from the same prompt and installs it after asking for an administrator password (`pkexec`, or `sudo`). Any other copy, such as an unpacked AppImage, never updates itself, and "Check for Updates…" says so.
- Tray: stock GNOME shows no tray item without the AppIndicator extension. Dotlore keeps syncing in the background, announces an update in a dialog, and launching it again brings its window back.
- "On screen lock or sleep" (encryption) is detected through logind and the desktop's screen saver, and the computer waits to suspend until the key is dropped. If logind cannot be reached, Dotlore warns and locks at once under that setting. A screen locker that tells neither, such as plain `i3lock`, is not detected.
- Cloud folder: Dotlore suggests the sync folders it finds in your home (`~/OneDrive*`, `~/Dropbox`, `~/Google Drive`, `~/Nextcloud`, `~/ownCloud`, `~/MEGA`, `~/Seafile`, `~/SynologyDrive`, `~/kDrive`, `~/Tresorit`, `~/Sync`), or pick any folder. Virtual mounts such as GNOME's Google Drive (gvfs) or pCloud's drive are not suggested, and often lack both hard links and a no-replace rename; publishing needs one of the two.
- AppImage: the file manager or browser it opens inherits the AppImage's library paths, which can make them misbehave on some distributions. The deb and rpm do not do this.

### 💻 macOS, Windows and Linux

Syncing works the same on all three, and a Mac, a Windows PC and a Linux computer can share one cloud folder. What differs:

| | macOS | Windows | Linux |
| --- | --- | --- | --- |
| Builds | Universal (Apple silicon + Intel), signed and notarized | Windows 11 x64 and ARM64, not code-signed (SmartScreen: "More info" → "Run anyway") | x86_64 and aarch64 AppImage, deb and rpm, not code-signed |
| `git` | The system `git` (Xcode Command Line Tools or Homebrew) | [Git for Windows](https://git-scm.com/download/win), required | The distro's `git` package (deb and rpm depend on it; AppImage users install it) |
| State folder | `~/Library/Application Support/dotlore/` | `%LOCALAPPDATA%\dev.dinhanhthi.dotlore` | `$XDG_DATA_HOME/dotlore`, by default `~/.local/share/dotlore/` |
| Start at login | Per-user LaunchAgent | Per-user `Run` registry key | XDG autostart entry in `~/.config/autostart` (with an AppImage, turn it off and on again after moving the file) |
| iCloud upload status ("Synced to cloud") and iCloud placeholder download | Yes | No (macOS only) | No, and iCloud Drive is not offered |
| About panel | Native macOS panel | A plain message box (the native panel is macOS only) | A plain message box |
| Executable bit | Kept and synced | Cannot be set on Windows; kept unchanged for your other computers | Kept and synced |
| Names Windows cannot hold (`CON.md`, a `:` in a name, a trailing dot or space) | Synced as usual | Reported in the Notices panel and never written; never deleted from your other computers | Synced as usual |
| Names that differ only in letter case (`Notes.md` beside `notes.md`) | Reported in the Notices panel and never written; never deleted from your other computers. One that was there before its twin stays, but its edits wait until one of the two is renamed or deleted on the other computer | Same as on a Mac | Synced as usual |

## ✨ Features

- **Files stay put** — never moved, never symlinked, never added to git history.
- **Project folders** — each project is a folder with an include-list of entries to sync.
- **Cloud folder, not a cloud API** — sync through any folder your cloud app keeps in sync: iCloud Drive, Google Drive, Dropbox, OneDrive, Box, MEGA, …
- **Immutable bundles** — each computer publishes its own git bundle; nothing in the cloud is rewritten.
- **Conflicts without markers** — the newer commit wins; the other version is kept as a sibling file.
- **Desktop + menu bar** — a three-column window and a compact status item.
- **Sensitive page** — a sidebar page with all sensitive files of every project in one tree, [encrypted in the cloud](#-encrypting-sensitive-files) by default.
- **Guided first run** — a short tour of the window and its icons; replay it from Settings → General → "Show the tour again".

## 🔄 How it works

Each project gets a private staging git repo under `~/Library/Application Support/dotlore/` (`%LOCALAPPDATA%\dev.dinhanhthi.dotlore` on Windows, `~/.local/share/dotlore/` on Linux). Dotlore copies the include-list into it, commits, and publishes an immutable git bundle to its own device folder in the cloud:

```
<cloud>/dotlore/<slug>/devices/<device-id>/000001.bundle
```

Other computers fetch and merge those bundles with the system `git`. On overlapping edits the newer commit wins, and the other version is kept as `<stem>.conflict-<device>-<blob>.<ext>`, so nothing is lost.

### 📏 Sync rules

- **Conflicts** — edits to different lines merge; on the same lines the newer commit wins and no markers are written. [More](https://dotlore.coprimal.dev/#conflicts)
- **Deletes** — an edit beats a delete; delete versus restore: the later wins, a tie keeps the file; a delete counts from when Dotlore sees it, so keep it running. [More](https://dotlore.coprimal.dev/#deleting-a-file)
- **Trash and history** — overwritten and deleted files go to a local trash (500 MB cap by default); each project keeps a local history of its versions. [More](https://dotlore.coprimal.dev/#trash-and-history)
- **Ignore lists** — a global never-list, plus a per-project list whose `!` lines re-include a path. [More](https://dotlore.coprimal.dev/#ignore-lists)
- **Sensitive files** — names that often hold secrets need confirmation and are never re-included by `!`. [More](https://dotlore.coprimal.dev/#sensitive-files)
- **Size limits** — files over 50 MB are skipped; symlinks are never followed. [More](https://dotlore.coprimal.dev/#size-limits)
- **Cloud folder** — any folder a cloud app syncs that supports hard links; settings sync as snapshots, and "Wipe cloud data" starts over in a new folder. [More](https://dotlore.coprimal.dev/#cloud-folder)

## 🔐 Encrypting sensitive files

Files that match your sensitive patterns can be encrypted in the cloud folder with one password:

```
This computer           cloud folder                             Other computer
plain file ──encrypt──► encrypted copy ──unlock with password──► plain file
```

1. **On by default, one password.** Dotlore asks once per cloud folder — during the first-run setup, or right after updating if you already sync sensitive files — and "Encrypt sensitive files" is the recommended answer. The other answer ("Keep unencrypted" in that prompt, "Don't encrypt" in Settings → Encryption) keeps the cloud copy readable, as before. Change it any time there; changing it rebuilds the cloud copy of every project. Files on your computers are not touched.
2. **Locked before it leaves your computer.** A file that matches your sensitive patterns is encrypted before it goes into the cloud folder. Any of your computers can encrypt without the password; only the password can decrypt.
3. **Your files on disk stay readable.** Only the cloud copy is encrypted, so AI tools and editors read the files as before.
4. **Unlock to receive.** To bring a sensitive change from another computer into your files, or to view one in Dotlore, unlock Dotlore with the password. While it is locked, only those files wait ("Waiting for unlock"); everything else keeps syncing. You choose when it locks again in Settings → Encryption: "Until app quits", "On screen lock or sleep" or "After N minutes idle" ("Lock now" locks at once).

> [!IMPORTANT]
> **5. Forget the password = wipe and sync again.** There is no password recovery, and Dotlore cannot decrypt the cloud copy without the password. The only fix is to wipe the cloud copy and sync again from your computers with a new password. Files on your computers are not touched by a wipe; any copy that differs between computers comes back as a conflict file.

### ⚠️ Limits

- Only content is encrypted: file names, sizes and change times stay visible to your cloud provider.
- A Mac still on Dotlore 0.9.9 or older keeps uploading sensitive files unencrypted until it is updated.
- A Mac on Dotlore 0.9.10 stops syncing the cloud folder once encryption is on, until it is updated.
- A pattern you mark sensitive later leaves its older, unencrypted history in the cloud until the next wipe.
- After "Change password…", the old password keeps working on the cloud copy until the next wipe.
- No password recovery (see above).
- The password-locked key is stored in your cloud folder, so a weak password can be guessed offline: use a long, unique password.
- Encryption covers the cloud copy only: everything Dotlore keeps on your computers (your files, older local history, and trash copies except those deleted while Dotlore was locked) is readable by anyone who can use that computer.
- Anyone who can write to your cloud folder could try to change the key or turn encryption off. Your other computers do not follow such a change on their own. Each one pauses sync until you approve the change there: enter the new password for a new key, or confirm that encryption is off. This also happens after you wipe with encryption on, since every encrypted wipe makes a new key. A computer that joins the cloud folder for the first time trusts the key it finds.
- Encryption does not detect older data being put back by someone who can write to the cloud folder.

## 🚀 Development

**Prerequisites:** [Rust](https://rustup.rs/) 1.89+, [Node.js](https://nodejs.org/) 20+, [pnpm](https://pnpm.io/), `git`, and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/) for macOS. On Linux, install these packages instead:

```bash
# Debian / Ubuntu
sudo apt install libwebkit2gtk-4.1-dev build-essential curl wget file libxdo-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev
# (build-essential brings dpkg-dev, which the AppImage step needs)
# Fedora (from the Tauri docs, not tried here), plus the C development tools group
sudo dnf install webkit2gtk4.1-devel openssl-devel curl wget file libappindicator-gtk3-devel librsvg2-devel libxdo-devel
```

**Stack:** a Rust engine in `src-tauri/` driving the system `git`; Tauri 2 with React 19, TypeScript and Vite in `src/`; Tailwind CSS v4 and shadcn/ui; CodeMirror 6 (`@codemirror/merge` for conflicts).

```bash
pnpm install
pnpm tauri dev          # desktop app
pnpm mockapp:dev        # browser UI with a mocked backend — http://localhost:38422
pnpm test
pnpm format:check
```

> [!TIP]
> `pnpm tauri dev` stores its state in `~/Downloads/dotlore-dev` (override with `DOTLORE_HOME`), so it can run beside an installed copy.
> That also gives it its own device identity, so point it at a separate cloud folder — see [A dev run has its own state directory](CONTRIBUTING.md#a-dev-run-has-its-own-state-directory).

On a Mac, Rust builds go to an external SSD: on a new one, follow [Cargo build cache](CONTRIBUTING.md#cargo-build-cache) before the first build.

The Windows installers are cross-built on a Mac: see [Windows builds](CONTRIBUTING.md#windows-builds) and [Windows tests](CONTRIBUTING.md#windows-tests).

### 📦 Build

```bash
export TAURI_SIGNING_PRIVATE_KEY="$(cat ~/.tauri/dotlore.key)"
export TAURI_SIGNING_PRIVATE_KEY_PASSWORD="…"
pnpm build              # → <target>/release/bundle/{macos/Dotlore.app, dmg/*.dmg}
DOTLORE_TARGET=x86_64-pc-windows-msvc pnpm build   # → <target>/x86_64-pc-windows-msvc/release/bundle/nsis/Dotlore_<version>_x64-setup.exe
```

`<target>` is `/Volumes/Thi2TB/cargo-target/dotlore` with the SSD config, or `src-tauri/target` without it.

On Linux, `pnpm build` writes `<target>/release/bundle/{appimage,deb,rpm}/` for this machine's architecture; `pnpm build --bundles deb` builds one format. `<target>` is `src-tauri/target` unless `.cargo/config.toml` says otherwise. See [Linux builds](CONTRIBUTING.md#linux-builds).

For a local test build, `pnpm build --bundles app` builds only `Dotlore.app`. It skips the DMG, whose script opens and resizes a Finder window on every build. Without the signing key, the build still ends with an error after the `.app` is written.

To build the signed and notarized release bundle without typing any secret (they come from the Keychain), run `pnpm release --expect-version <version> --build-only`. `pnpm release --expect-version <version>` also tags and publishes the release from this Mac. Setup and runbook: [`.github/release-setup.md`](.github/release-setup.md).

## 🌐 Website

The landing page at [dotlore.coprimal.dev](https://dotlore.coprimal.dev) is static HTML in [`website/`](website/), deployed on every push to `main`.

## 🤝 Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for the invariants the engine depends on.

## 📄 License

MIT © [Coprimal](https://coprimal.dev). See [LICENSE](LICENSE).

## 🧩 More apps from Coprimal

[FlyPad](https://flypad.coprimal.dev) · [Histq](https://histq.coprimal.dev) · [Dblore](https://dblore.coprimal.dev) · [EchoDiar](https://echodiar.coprimal.dev) · [PopGuy](https://popguy.coprimal.dev) · [Memlore](https://memlore.app) · [Xpense](https://xpense.coprimal.dev) · [LocalChat](https://localchat.coprimal.dev) · [Coding Friend](https://cf.coprimal.dev) · [face-grouper](https://github.com/Coprimal/face-grouper) · [CmdTab](https://github.com/Coprimal/CmdTab) · [SimpleMapper](https://github.com/Coprimal/SimpleMapper) · [OpenDisplay](https://github.com/Coprimal/OpenDisplay) · [FastMoji](https://github.com/Coprimal/FastMoji) · [SegDown](https://github.com/Coprimal/SegDown) · [Quick Clear](https://github.com/Coprimal/quick-clear-chrome)
