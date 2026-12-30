# Contributing

## Build

From the repo root:

```sh
pnpm install
pnpm tauri dev
pnpm test
pnpm smoke:two-devices
pnpm format:check
pnpm build
```

`cargo build --manifest-path src-tauri/Cargo.toml` must be warning-free. `pnpm tauri dev` and `pnpm build` build the UI from `src/` into `dist` for you.

### A dev run has its own state directory

`pnpm dev` and `pnpm tauri dev` set `DOTLORE_HOME` to `~/Downloads/dotlore-dev`, so a dev run can sit beside the installed app (both lock `<home>/app.lock`; the second one exits silently). An explicit `DOTLORE_HOME` overrides it. The path lives only in `scripts/dev-home.sh` — keep it that way, or `pnpm reset:dev` could wipe the installed app's state.

Still shared with the installed app:

- **Start at login** — toggle it only in the installed app, or your computer launches your debug binary at login.
- **Updates** — in a dev run, choose "Later" on any update prompt, or the released app overwrites your dev bundle.
- **Cloud folder** — a dev run is a separate device. Point it at a different cloud folder, or it leaves a permanent `devices/<id>/` entry.

On Linux the installed app's state is in `~/.local/share/dotlore`, and `pnpm reset:dev` never touches it. It does remove what is keyed by the app identifier and so shared with the installed app: `~/.local/share/dev.dinhanhthi.dotlore`, `~/.cache/dev.dinhanhthi.dotlore` and the start-at-login entry `~/.config/autostart/dev.dinhanhthi.dotlore.desktop` (the `XDG_*` variables move all three). Without `--yes` it only lists what it would remove.

### Cargo build cache

`src-tauri/Cargo.toml` sets a `dev` profile that keeps `target/` small on macOS:

```toml
[profile.dev]
opt-level = 1
split-debuginfo = "off"               # no per-codegen-unit .o files (the bulk of a 10 GB target)
incremental = false                   # no incremental cache (GBs per crate)

[profile.dev.package."*"]
debug = "line-tables-only"            # dependencies keep enough for backtraces
incremental = false
```

On each new Mac, create `~/.cargo/config.toml` (outside git) with the same profile and no `target-dir`; keep the two identical. Each Rust project builds into its own folder on the external SSD (see [Target on the external SSD](#target-on-the-external-ssd)). Delete an old `src-tauri/target/` once the SSD config is in place: Cargo no longer sees it.

Clean up stale artifacts with `pnpm sweep:cargo` (needs `cargo install cargo-sweep`):

```sh
pnpm sweep:cargo                 # unused for 14 days
pnpm sweep:cargo -- --dry-run
pnpm sweep:cargo -- --days 7
pnpm sweep:cargo -- "$HOME/git"  # every Cargo project under that tree
```

After a release, `/cf-ship` runs `pnpm release --expect-version X.Y.Z --clean-local`: once vX.Y.Z is published and latest, it runs `cargo sweep --time 7` on this repo's target dir (skipped when the SSD is not mounted); the bundles stay.

Never `find -mtime … -delete` inside `target/`.

### Target on the external SSD

This repo's build output lives on an external SSD to free space on the internal disk. A repo-root `.cargo/config.toml` (gitignored, one per machine) sends every build there. That covers `pnpm tauri dev`, `cargo test`, `cargo clippy`, rust-analyzer and `scripts/build.sh`:

```sh
cp .cargo/config.toml.example .cargo/config.toml   # set the volume path if it differs
mkdir -p /Volumes/Thi2TB/cargo-target/dotlore
```

Cargo reads config files from the current directory upward, and `$HOME` has the lowest priority. This `target-dir` therefore applies whether you run from the repo root or from `src-tauri/`. Check it in `src-tauri/`:

```sh
cargo metadata --no-deps --format-version 1 | jq -r .target_directory
```

An environment `CARGO_TARGET_DIR` still overrides both. `scripts/build.sh` unsets it, asks `cargo metadata` for the target dir, then runs the Tauri build. The release bundle lands at `/Volumes/Thi2TB/cargo-target/dotlore/release/bundle/macos/Dotlore.app`, with the `.dmg` and updater artifacts beside it. Without `.cargo/config.toml` (a Mac without the SSD set up) the same script builds into `src-tauri/target`. `scripts/release-local.sh` finds the bundle the same way, so it works with either.

Unplug and replug: macOS mounts the volume at `/Volumes/Thi2TB` again. The path and Cargo's fingerprints stay valid, so the next build reuses the cache. While the SSD is out, builds fail with `failed to create directory /Volumes/Thi2TB/cargo-target/…`: `/Volumes` is root-owned, so Cargo cannot create the path. Nothing falls back to the internal disk. Plug the SSD in and rerun.

- **The SSD mounts as `Thi2TB 1`:** another volume with the same name is mounted. Eject that one (`diskutil list`, `diskutil unmount`), then remount the SSD (`diskutil mount <identifier>`) so it gets `/Volumes/Thi2TB` back.
- **The volume was renamed:** update `target-dir` in `.cargo/config.toml`.
- **Builds still go to the internal disk:** `CARGO_TARGET_DIR` is set in the environment (`echo $CARGO_TARGET_DIR`), or the config sits in `src-tauri/.cargo/` instead of the repo root.
- **Free space:** `pnpm sweep:cargo` follows the same config. You can also delete `/Volumes/Thi2TB/cargo-target/dotlore`. `cargo clean` only clears this repo's SSD directory.
- **Spotlight** indexes the SSD. If the SSD holds only caches, `sudo mdutil -i off /Volumes/Thi2TB` stops that (optional).

`node_modules` stays on the internal disk. pnpm hardlinks it from its store, so a copy on another volume would take more space, not less. `~/.tauri` holds updater signing keys, not a cache.

### Windows builds

The Windows installers are cross-built on a Mac with [cargo-xwin](https://github.com/rust-cross/cargo-xwin); nothing is built on Windows. One-time setup:

```sh
cargo install --locked cargo-xwin
brew install llvm nsis
rustup target add x86_64-pc-windows-msvc aarch64-pc-windows-msvc
```

Then build one NSIS installer per architecture:

```sh
DOTLORE_TARGET=x86_64-pc-windows-msvc bash scripts/build.sh
DOTLORE_TARGET=aarch64-pc-windows-msvc bash scripts/build.sh
```

Each lands at `<target>/<triple>/release/bundle/nsis/Dotlore_<version>_{x64,arm64}-setup.exe` with its updater `.sig` (export `TAURI_SIGNING_PRIVATE_KEY` and `_PASSWORD` as for a macOS build). `scripts/build.sh` and `scripts/windows-tests.sh` already export everything cargo-xwin needs:

- `XWIN_CACHE_DIR=/Volumes/Thi2TB/cargo-target/xwin-cache`, so the downloaded MSVC CRT and Windows SDK live on the SSD.
- `scripts/xwin-shims/` first on `PATH`: its `clang` shim lets `ring` build for `aarch64-pc-windows-msvc` (it builds with plain clang and chokes on cargo-xwin's clang-cl `/imsvc` flags) and runs the real clang from Homebrew's `llvm`.
- `-C link-arg=/IGNORE:4099` for both Windows targets: the CRT ships without PDBs, and LNK4099 is the only linker warning suppressed.

makensis always prints `warning 5202: -OUTPUTCHARSET is disabled for non Win32 platforms.` on a Mac. It is expected: never treat a `warning` line in the build output as a failure.

The installer is per-user (`installMode: currentUser`): it installs into `%LOCALAPPDATA%\Dotlore` without admin rights. A silent `/S` install also creates a desktop shortcut, which the uninstaller removes; the uninstaller's "Delete the application data" removes `%LOCALAPPDATA%\dev.dinhanhthi.dotlore`. The installers are not Authenticode-signed, so SmartScreen asks on first run ("More info" → "Run anyway").

### Windows tests

```sh
scripts/windows-tests.sh <aarch64|x86_64> <lib|two_devices|all> [filter]
```

It cross-builds the test executables on the Mac (`cargo xwin test --no-run`), copies only those into the VMPal Windows VM's `Downloads` (never the Desktop), runs them there, and exits with the guest run's status. Never build, clone or install a toolchain inside a VM. It refuses a VM that is stopped, unreachable, without agent control or busy (a controller or mask in use), and never starts or takes over one. With more than one Windows VM in VMPal, set `DOTLORE_WIN_VM` to the id or exact name of the one to use. That VM needs Git for Windows and the Visual C++ runtime (`VCRUNTIME140.dll`) installed: without the runtime Windows shows an error dialog and the run hangs behind it.

### Linux builds

The maintainer builds and tests Linux from the Mac, in two VMPal build VMs: `bash scripts/linux-vm.sh test <aarch64|x86_64> [cargo test args]` runs the working tree's tests, and `bash scripts/linux-vm.sh release` makes the signed packages of a release (see [release-setup.md](.github/release-setup.md#linux-files-in-a-release)). On a Linux machine:

Linux bundles are built on Linux, for that machine's own architecture; there is no cross build, and `DOTLORE_TARGET` is refused. Install the packages listed under [Development](README.md#-development) in the README, then:

```sh
pnpm install
pnpm build                 # AppImage, .deb and .rpm
pnpm build --bundles deb   # one format
```

The bundles land in `<target>/release/bundle/{appimage,deb,rpm}/`; `<target>` is `src-tauri/target` unless `.cargo/config.toml` says otherwise. Export `TAURI_SIGNING_PRIVATE_KEY` and `_PASSWORD` as for a macOS build: without them the bundles are written and the build then fails at signing. The Tauri bundler downloads the AppImage tooling on the first build. `scripts/build.sh` runs that tooling unpacked, so it needs no FUSE: it exports `APPIMAGE_EXTRACT_AND_RUN=1` unless the variable is already set. It then packs the AppImage again, and signs it again if it was signed: without the bundled `libwayland-*`, which leaves the window blank on a distribution with a newer Mesa (seen on Ubuntu 26.04), and with an `xdg-open` that drops the AppImage's own library paths, which break the host programs it starts, and with an `AppRun` that drops the same paths, which kept the app from reopening after an update. On Debian and Ubuntu the AppImage step also needs `dpkg-architecture` (package `dpkg-dev`, which `build-essential` brings in). Tests run natively with `pnpm test`.

Verified on Debian 13 x86_64 with Rust 1.101 (the minimum stays 1.89): `Dotlore_<v>_amd64.AppImage` (about 97 MB), `Dotlore_<v>_amd64.deb` and `Dotlore-<v>-1.x86_64.rpm` (about 10 MB each), plus a `.sig` for each when the updater key is exported.

### Idle benchmark

Two dev tools measure Dotlore at rest. Neither ships in the app.

- **`idle_bench`** (`src-tauri/examples/idle_bench.rs`) times the engine alone, with no app or UI.
  - `seed --out <dir> --shape f1|f3 --scale N [--devices D]` builds a synthetic fixture: `<dir>/home` (the `DOTLORE_HOME`), `<dir>/user` (the `HOME`, with a fake `~/.claude` root), `<dir>/provider` (the cloud folder) and, per extra device, `<dir>/dev<k>/home` and `<dir>/dev<k>/user`. F1 has the shape of a real install: 35 roots and about 9064 tracked files at scale 1. F3 has 3 × the files per root. `--devices` defaults to 2. `seed` refuses a non-empty `--out`.
  - `cycles --out <dir> -k K` times one first `sync_all`, then K idle ones, and one `tracked_files` pass over all roots. It writes `<dir>/cycles.json` with `tracked_total`, `first_ms`, `idle_ms_median`, `idle_ms_max` and `tracked_files_ms`.
- **`pnpm bench:idle`** (`scripts/bench-idle.sh`) measures the whole `dotlore` process and prints one markdown row: the fixture shape, scale, devices and tracked total, the load average, the closing `sample` length (`sample s`), C_self, C_all, CPU-s per poll, RSS min/max/end, T_range (thread count, max minus min), T_blk (threads inside `tracked_files`), P_mirror (`root_to_staging` ÷ `sync_root` samples), P_chain (`open_chain` + `inspect` ÷ non-idle daemon-thread samples) and WebContent RSS.
  - `--app <bin> --fixture <dir>` launches the app on the fixture. After `--warmup` seconds (default 120) it reads `ps` every 5 s for `--window` seconds (default 300), then runs `sample` for one daemon period, 30 s plus `idle_ms_median` from `cycles.json` rounded up to whole seconds (40 s fallback for `--attach`, marked `*` in the `sample s` column), for the T_blk, P_mirror and P_chain frames.
  - `--attach <pid>` measures an app that is already running. Its C_all is `n/a`.
  - `--close-window` closes the main window after the warm-up. Without Accessibility permission the window state is `N/A`.
  - `--record <file> --label <text>` appends the row to a file.

**Fixture isolation.** Seed a fixture, then time it, from the repo root:

```sh
cargo run --release --manifest-path src-tauri/Cargo.toml --example idle_bench -- seed --out "$TMPDIR/dotlore-bench/F1" --shape f1 --scale 1 --devices 2
cargo run --release --manifest-path src-tauri/Cargo.toml --example idle_bench -- cycles --out "$TMPDIR/dotlore-bench/F1" -k 10
pnpm bench:idle --app "$BENCH_BIN" --fixture "$TMPDIR/dotlore-bench/F1"
```

`BENCH_BIN` is the bench build below. `--app` runs the app with `DOTLORE_HOME=<dir>/home HOME=<dir>/user`. The script never seeds: it exits non-zero when `fixture.json` or `cycles.json` is missing, when their scales differ, or when `devices` is not 2, and names the `idle_bench` step to run. Never run a dev or bench build against your real home. Measure the installed app on your real data only with `--attach`.

**How C_all is measured.** `ps -S` does not count reaped children on macOS, so `ps` misses the `git` processes the engine spawns. `--app` therefore launches the app twice on the same fixture under `/usr/bin/time -l`, which does count them. Run A lasts the warm-up; run B lasts the warm-up, the window and the `sample`. For each run, children = time's user + sys minus the app's own `ps -o time=` read just before TERM. Then `C_all = C_self + (children_B − children_A) / span × 100`, with span = real_B − real_A, so the startup cost cancels out. Each row records the load average.

**Bench build.** Build a host-arch release bundle:

```sh
(cd src-tauri && ../node_modules/.bin/tauri build --bundles app --config '{"bundle":{"createUpdaterArtifacts":false}}')
BENCH_BIN=/Volumes/Thi2TB/cargo-target/dotlore/release/bundle/macos/Dotlore.app/Contents/MacOS/dotlore
```

Do not use `pnpm build` here: `scripts/build.sh` builds `universal-apple-darwin` and needs the updater signing key.

**PASS** ("idle near zero"), read from the F1 window-open row (the F3 window-open row only for scaling):

- `C_all(F1) < 2.0`
- `RSS_max < 150` MB
- `T_range ≤ 5` and `T_blk ≤ 2`
- Scaling: `C_all(F3) ≤ 1.5 × C_all(F1)`, or `C_all(F3) − C_all(F1) < 0.3`

`--close-window` and `--attach` rows are for information only.

## Website and updates

The repository moved from `dinhanhthi/dotlore` to `Coprimal/dotlore` after 0.9.6.

- **Hosting:** `website/` deploys through `.github/workflows/pages.yml` (held until the version badge names a published release). Settings > Pages > Source = "GitHub Actions", custom domain `dotlore.coprimal.dev` with Enforce HTTPS. The domain is verified for the Coprimal org; Cloudflare DNS has a CNAME `dotlore` -> `coprimal.github.io` (DNS only).
- **Update feed:** `plugins.updater.endpoints` in `src-tauri/tauri.conf.json` is `https://github.com/Coprimal/dotlore/releases/latest/download/latest.json` since 0.9.7. Builds <= 0.9.6 read `https://github.com/dinhanhthi/dotlore/releases/latest/download/latest.json`, which GitHub redirects to the new owner. `latest.json` is a release asset uploaded by `scripts/release-local.sh`; nothing else serves it.
- **Old addresses:** `dotlore.dinhanhthi.com` 301s to `dotlore.coprimal.dev` (path and query kept) through a Cloudflare redirect rule on the `dinhanhthi.com` zone; its DNS record must stay proxied for the rule to run.
- **Never:** create a repo named `dinhanhthi/dotlore` (it takes over the old path and breaks GitHub's redirects, so builds <= 0.9.6 stop updating), remove the redirect rule or unproxy the old record, or change the `identifier` (`dev.dinhanhthi.dotlore`) or the updater `pubkey`.
- **Feed check:** `curl -sIL https://github.com/dinhanhthi/dotlore/releases/latest/download/latest.json` ends at HTTP 200, and `curl -sI 'https://dotlore.dinhanhthi.com/x?y=1'` answers 301 with `location: https://dotlore.coprimal.dev/x?y=1`.

## Layout

- `src/` — React/TypeScript frontend.
- `src-tauri/` — Tauri shell and engine (package and binary `dotlore`). `main.rs` is the only environment reader; `lib.rs` exports `pub fn run(home, home_dir)`.
- `mockapp/` — browser-only UI preview with mocked IPC: `pnpm mockapp:dev` (http://localhost:38422). Fix `mockapp/mocks/`, never `src/`, to make it work. See [`mockapp/README.md`](mockapp/README.md).
- `website/` — static landing page, deployed to GitHub Pages on push to `main`, held until the version badge names a published release. Do not couple it to `src/`. See [`website/README.md`](website/README.md).

`mockapp/` and `website/` never ship and never trigger a version bump.

Modules added for Windows support in `src-tauri/src/` (`nofollow.rs` and `portable.rs` build on every OS):

- `nofollow.rs` — no-follow path walk shared by the mirror and the entry picker: each component is opened from its parent's handle without following a link (`openat` + `O_NOFOLLOW` on unix, `NtCreateFile` with `FILE_OPEN_REPARSE_POINT` on Windows).
- `portable.rs` — cross-OS path rules: names NTFS cannot hold, case collisions, and the single place a git path becomes a `Path`.
- `login_win.rs` — start at login on Windows, as the `Dotlore` value under the per-user `Run` key, through `windows-sys` (no `reg.exe`).
- `session_win.rs` — locks the encryption session when the screen locks or Windows suspends, under the "On screen lock or sleep" policy.

Modules added for Linux support in `src-tauri/src/`:

- `login_linux.rs` — start at login on Linux, as an XDG autostart entry written in process. `main.rs` hands it `XDG_CONFIG_HOME` and `APPIMAGE`.
- `session_linux.rs` — locks the encryption session when the screen locks or the computer suspends, under the same policy, over D-Bus: logind (`PrepareForSleep`, session `Lock` / `LockedHint`) and the `ActiveChanged` signal of the freedesktop, GNOME, Cinnamon, MATE and Xfce ScreenSaver interfaces. It holds a logind delay inhibitor, so the computer does not suspend before the key is dropped. It fails closed: if logind cannot be reached, then under "On screen lock or sleep" it locks at once and warns. Under another policy it only logs, so a computer without logind is not warned at every start.
- `instance_linux.rs` — a second launch brings back the running copy's window: the running copy listens on `<state folder>/app.sock` (mode 0600, replaced only while holding `app.lock`; anything there that is not a socket is left alone). Keyed by the state folder, so a dev copy with another `DOTLORE_HOME` starts on its own.
- `tray_linux.rs` — tells whether the desktop shows tray icons (a `StatusNotifierWatcher` on the session bus). Where it does not, a background check that finds an update prompts in a dialog. It also keeps the tray icon's files in `<state folder>/tray-icons` (mode 0700), not in a `/tmp` folder shared with other users.
- `webview_linux.rs` — ends the window's WebKit web process when the window is destroyed (WebKitGTK would keep one alive per closed window), and reloads the page when that process dies; a second death within 10 s closes the window, and the tray or a second launch builds a new one.

## Known limits on Windows

- `tauri-plugin-single-instance` is keyed by the app identifier, not by `DOTLORE_HOME`, so a second dev copy with another `DOTLORE_HOME` hands off to the first instead of starting (dev and test only).
- NTFS updates timestamps lazily for a writer that keeps a file open, so a change may only be picked up once that writer closes the file. It heals on close.
- Names Windows cannot hold (reserved device names such as `CON.md`, a `:` in a name, a trailing dot or space, names that differ only in case) are reported in the Notices panel and never written on Windows. They are never deleted from other computers. On a Mac this applies only to names that differ in case (on a volume that ignores case) and names that are not UTF-8. Limits while such twins exist: an edit made here to the file that was there first does not sync; once the other computer removes one twin, the remaining one's version lands and the edit goes on as `<name>.restored.<ext>` beside it (a sensitive file: in the trash only). If the other computer deletes both, the file that is still here is published again. Twins that Dotlore 0.13.0 or older made itself, when a file or folder was renamed on a Mac by the case of a non-ASCII letter only (`Đồ án` to `đồ án`), are treated the same: they stop syncing and are reported until one is removed on a Linux computer, or the file or folder gets a different name. On a Mac the volume of the state folder decides whether letter case counts, also for a project on another volume.
- The executable bit is kept for Mac and Linux peers but cannot be set on a Windows file.
- iCloud upload status, the `brctl` placeholder download and the native About panel are macOS only.

## Known limits on Linux

- Stock GNOME without the AppIndicator extension shows no tray item. Dotlore keeps syncing, a found update is announced in a dialog, and launching Dotlore again brings the window back.
- The tray item has no tooltip (AppIndicator has none); a click opens the menu.
- There is no iCloud: upload status and placeholder download are macOS only, and iCloud Drive is not offered.
- Publishing needs hard links or an atomic no-replace rename (`renameat2` with `RENAME_NOREPLACE`) in the cloud folder; a folder with neither cannot be used. Virtual mounts such as GNOME's Google Drive (gvfs) or pCloud's drive are not suggested and often lack both.
- File watching uses inotify, and the watcher never follows symlinks. A project folder or cloud `dotlore` folder that is itself a symlink is polled every 30 s instead. A very large tree can exceed `fs.inotify.max_user_watches`, and a folder may hold a directory you cannot read (a container's data folder); that project then falls back to polling every 30 s, and watching it is tried again every 10 minutes (for the quota, raise the sysctl).
- A screen locker that tells neither logind nor a ScreenSaver interface, such as plain `i3lock`, is not detected.
- A `%` in the install path may keep some desktops from launching the autostart entry, and after moving an AppImage file "Start at login" has to be turned off and on again.
- Tried on one desktop, Ubuntu 26.04 with GNOME on Wayland. arm64: the window, tray and opening folders from the AppImage and the deb, screen lock from the AppImage, sync from the deb, and updating itself from both (the AppImage reopens; the deb asks for the password first). x86_64: the window and tray from the AppImage and the deb; its Rust tests pass on Ubuntu 22.04 through Rosetta. Untested: the rpm, other desktops, an x86_64 update, a real suspend.

## Invariants

Breaking any of these loses or leaks user data.

- **No shell, ever.** `std::process::Command` with argv arrays. On macOS only `git`, `brctl`, `hostname`, `launchctl` may run; on Windows only `git` (the device name comes from `GetComputerNameExW` and start at login from the registry, both in process); on Linux only `git` may run (the device name is read from `/proc/sys/kernel/hostname` and start at login is a file under `~/.config/autostart`, both in process). This governs the sync engine. _Exceptions:_ `tauri-plugin-updater`, reached only from `src-tauri/src/updater.rs`: on macOS it runs `touch`, re-execs the app, and may use an admin AppleScript to move the new bundle; on Windows it runs the downloaded NSIS installer; on Linux it replaces the AppImage in place and runs only the restarted app, or for a deb or rpm install runs `dpkg -i` / `rpm -U` through `pkexec`, falling back to `sudo -S` with a `zenity` or `kdialog` password prompt, or to plain `sudo`, and then the restarted app. A copy that is none of the three never updates itself (`updater::updates_itself`). And on Linux `tauri-plugin-opener` runs `xdg-open` (its fallbacks: `gio open`, `gnome-open`, `kde-open`) to open a folder, reached from `commands::open_folder`, or a link, from the title bar's `openUrl`. Nothing in the engine may call either.
- **Hermetic git.** Every call goes through `Git::command`, which runs `env_clear()` and sets only the hermetic variables (`GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`, author/committer, `GIT_EDITOR=true`, `GIT_TERMINAL_PROMPT=0`) plus `PATH`, on every OS: `PATH` is the only ambient variable passed through. Never switch to `env_remove`: `GIT_CONFIG_PARAMETERS` and `GIT_TEMPLATE_DIR` both reach code execution, and a denylist cannot keep up.
- **No console windows.** On Windows every child process gets `CREATE_NO_WINDOW` (`git::no_window`), or each `git` call would flash a console.
- **No environment reads.** Only `main.rs` calls `config::default_home()`. Everything else takes `home: &Path`. On Windows `USERPROFILE` and `LOCALAPPDATA` are read only there too (`main.rs` and `config::default_home`). On Linux `XDG_DATA_HOME` is read in `config::default_home`, and `XDG_CONFIG_HOME` and `APPIMAGE` only in `main.rs`, which hands them to `login_linux` through `dotlore::set_environment`.
- **The cloud is immutable.** Publish under a temp name, install with no-replace, never rewrite or delete. Settings snapshots (`<cloud root>/_settings/<device-id>/<seq>.json`, `settings.rs`) follow the same rule; `_settings` can never be a slug. A project's display name is never rewritten in its manifest: a rename syncs as the `names.<slug>` settings key, merged by gen like every other synced setting (agents keep their folder name). _Exception:_ `Engine::wipe_cloud_data` (`wipe_cloud_data_with`), reached only from the Settings "Wipe cloud data" confirm dialog, is the only code that deletes cloud data. No sync path may call it.
- **One cloud directory per epoch.** The cloud root is `<provider>/dotlore` (the legacy layout) until the first wipe, then the joined epoch directory `<provider>/dotlore/e-<id>/`, which holds the same `<slug>/` and `_settings/` layout. A wipe writes `e-<new>/epoch.json` first (write-once, `created_at` above every known epoch), then deletes every other entry of `<provider>/dotlore`, so pre-wipe and post-wipe bundles never share a path. A new slug can never match `e-<16 chars>`. Builds <= 0.9.9 list only top-level folders holding `manifest.json`, so they never see `e-<id>/`. A Mac that reads a newer epoch rejoins it (`Engine::ensure_epoch`): it moves each staging repo `repos/<slug>` into `recovery/` (never deleted), deletes only `tmp/`, and never deletes anything in the cloud. An `epoch.json` dated more than `config::EPOCH_MAX_SKEW_SECS` (one day) ahead of this Mac's clock is not an epoch (untrusted, it would outrank every later wipe): it is not joined while it stays that far ahead, its directory holds cloud writes for one grace like an in-flight folder, and a wipe never dates itself after it. A rewritten `created_at` in the joined directory is ignored: the same epoch is never rejoined as a newer one. While a wipe looks in flight (own bundles gone, or an `e-*` folder without a readable `epoch.json`) every cloud write is refused (`CloudRefused`, the root shows `Pending`) for a grace of `config::EPOCH_GRACE_SECS`, persisted in `config.epoch_timers`. A rejoin that changes the key or turns encryption off is not joined on its own: it waits for `Engine::approve_rekey` (the new password) or `Engine::confirm_downgrade`. `config.trusted_recipients` is set only by this Mac's own wipe or enable, a provider switch (`carry_epoch`), an approval, or the one-time seed from the joined epoch. It is never taken from an epoch's `created_by`.
- **Live files are sacred.** Conflict markers, `.conflict-*` siblings, `.dotloreignore`, `.dotloreignore-project` and `.dotloreproject` stay in staging. `mirror::apply_to_root` fails closed: drifted paths are skipped and reported, never overwritten. Before it deletes or overwrites a live file it copies the old bytes to `<home>/trash/<slug>/<date>/<time>/<path>`, and a failed copy aborts the write. A capture (`Repo::commit_local` and the transaction reconcile) copies the HEAD bytes of each file the user removed into the trash before it commits the deletion, only when the live file is really gone (a metadata check; a symlink on the path means no copy, and an ignore, sensitive or size-limit exclusion keeps its live file, so none either). It fails closed too: a failed copy leaves the deletion uncaptured until the next cycle. The trash is local only: never captured, published, or removed by "Wipe cloud data". User-requested restores, from the trash and from history, are the only live writes that do not go through `mirror::apply_to_root` (sync cycles and conflict resolution both do): they go through `mirror::restore_to_root` (`Engine::restore_from_trash`) or `mirror::restore_state_to_root`, which `restore_to_root` delegates to; both run under the home lock, never follow symlinks or write protected names, a Replace trashes the current live file first, and a Keep both copy takes the live file's permissions. A Keep both copy the include-list does not cover is added as a tracked file entry under the same home lock, followed by a cycle, unless it or its original matches a sensitive pattern or the path or a parent folder has a `Removed` record (never published without the `track_entry` confirmation). Trash delete and empty (`trash.rs`) also take the home lock and never follow symlinks. `trash::prune_to_cap(&HomeLock, home, cap_bytes)` (the trash size cap) never takes the home lock itself, so it runs only where the lock is held: after an apply or a capture wrote trash (`Engine::settle`), when the cap changes (`set_trash_max_mb`, or an imported cap in `sync_settings_locked`), and at daemon startup through `Engine::prune_trash`, which takes the lock first; it never leaves `<home>/trash` and never follows symlinks. `trash::delete_older_than` takes the home lock itself, like `delete` and `empty`. `config::lock` is not re-entrant, so nothing holding it may call them.
- **Newer-wins presence rule.** When one side deletes a path and the other restores it, the newer last user event on that path wins and a tie within `conflict::PRESENCE_TIE_SECS` keeps it; content edits still beat deletes. `conflict::settle_presence` runs inside every real merge (`Repo::merge_remote` and the transaction reconcile), after `resolve_index`, and changes nothing when the two heads have no merge-base. An event is a non-merge commit whose subject starts with `local ` or `resolve `; its time is capture time (when Dotlore commits), not action time. New synthetic commit subjects (baselines, merges) must not start with either prefix. Identical-tree shortcuts (adopt-smaller-hash in `merge_remote`, settled refs in `needs_merge`) must still merge heads whose user events differ (`repo::histories_differ`), and must still collapse equivalent merges by hash so devices converge.
- **Relinking archives the old staging, never deletes it.** Link, and "Choose new folder…" (`Engine::relocate_root`, which reuses Link's steps), move the slug's old staging repo `repos/<slug>` into `recovery/`, start a fresh one and adopt the cloud history. The folder is then captured on an empty baseline and merged with the cloud history as unrelated histories (no merge base). Files identical on both sides merge with no conflict sibling. A file that differs, such as one edited locally while the folder was missing, becomes a whole-file conflict even where a normal sync would have merged the lines: one version stays live, the other is the conflict side, and both reach every device. A file another device deleted while this device's folder was missing comes back on every device if the folder still holds it: the relink undoes that delete instead of losing data. `relink_after_remove_onto_moved_folder` (`two_devices.rs`) pins this.
- **Sensitive files are never re-included.** Capture drops any file a project `!` line re-included when it matches a sensitive pattern or is listed in `project::NEVER_REINCLUDE` (`mirror::ReincludeGuard`, applied in `Repo::commit_local` and the transaction reconcile). This covers lists from other Macs too. Two floors hold whatever a stored list says. The Secret floor: `project::SECRET_PATTERNS` always applies, and a custom sensitive list only adds to it (two matchers ORed, never one joined text, so a custom `!` line cannot unmark a builtin). The never floor: capture always ignores `project::NEVER_FLOOR` (the root-anchored credential lines and Claude Code's `backups/` copies of `.claude.json`), and the re-include guards block it too, even when the committed never-list lacks those lines.
- **No Secret plaintext in a publishable commit while encryption is on.** Secret paths enter staging sealed through the codec (`mirror::Codec`, carried by every `Repo` that seals, including `AddSeed::materialize` and every `Transaction`): the mirror pass, the transaction reconcile and `conflict::resolve` seal, and a history or trash restore's `.restored` copy is Secret by its source, so the next capture seals it. The backstop is `Repo::refuse_plaintext`, run by `publish` before it reserves a bundle number: a Secret path tracked by that commit's own include-list (conflict siblings excepted) whose blob is not an envelope fails with `PlaintextRefused`.
- **Live writers refuse envelopes.** An envelope (starts with `crypt::MAGIC`, `DOTLORE\0`) is opened before it is written live, or the write fails with `mirror::Locked`. A ciphertext never lands in a live file.
- **Envelopes are recognised by content**, never by the local sensitive matcher: encrypt by pattern, decrypt by content. A path whose staged blob is already an envelope stays sealed even after its pattern is removed (sticky).
- **One key per epoch; key wraps are write-once.** The recipient lives in the write-once `e-<id>/epoch.json` (format 2, `cloud::EPOCH_FORMAT_ENCRYPTED`) and locally in `joined_epoch`, never in a settings slot. Password wraps go to `e-<id>/_keys/<seq>-<device>.json` through `Cloud::write_key_wrap`, which never reuses a `(seq, device)` name (an iCloud stub counts); `<home>/key-wrap.json` is the durable cached copy. The password and the unlocked identity are never written to disk. A plain wipe still writes format 1 (`cloud::EPOCH_FORMAT`): raising the joinable format never changes that.
- **Gates are narrow.** Unlock gates apply only while encryption is on, and only to Secret or sticky paths (`.restored` copies included) or envelope content; with encryption off nothing asks for a password. A locked gate returns `commands::LOCKED_ERROR` as is: the UI matches that exact string to open the unlock dialog. Unlock and lock never take the engine mutex or the home lock (`engine::unlock_identity` and the shared `crypt::IdentityHandle`), so they never wait for a daemon pass.
- **Demo mode reaches no command.** `src/lib/tauri-gate.ts` is the only module that imports Tauri's `invoke` and `listen` (`src/lib/demo.test.ts` enforces it). In demo mode (the tour) it answers reads from `src/lib/demo.ts` and refuses every other command without calling `invoke`.
- **Symlinks are never followed** and never replaced.

## Trust boundaries

Treat as attacker-controlled:

1. **The cloud folder** — `manifest.json`, `device.json`, `epoch.json`, key wraps (`_keys/`, read capped at `cloud::MAX_KEY_WRAP_BYTES`, KDF parameters capped before the KDF runs), `_clients/` markers, bundle and device names. Every path component goes through the single-plain-component guard. A manifest's `display_name` is the name at creation only; a later rename arrives as a `names.<slug>` setting, checked like any peer setting.
2. **Incoming change sets** — reject `..`, absolute, empty and out-of-list paths, and check the source file in staging for symlinks too.

Synced files hold API keys: widening permissions, leaving temp copies, or logging content are security bugs.

## Dependencies

Locked to `anyhow`, `serde`, `serde_json`, `ignore`, `notify` (`tempfile` for tests), plus the RustCrypto crates for sensitive-file encryption (`crypt.rs`): `x25519-dalek`, `chacha20poly1305`, `hkdf`, `sha2`, `argon2`, `zeroize`, `getrandom`. They give an age-style recipient encryption (X25519 + HKDF-SHA256 + ChaCha20-Poly1305, Argon2id password wrap) without the `age` crate's ~58 packages. On Windows only, `windows-sys` for the in-process Win32 calls (no-follow opens, the `Run` key, power and session notifications, the computer name) and `tauri-plugin-single-instance`. On Linux only, `gio` (already part of Tauri's GTK stack, no new package) for D-Bus: screen lock, sleep and the tray watcher. Also `webkit2gtk` (the same: already built by Tauri) to end or reload the window's web process. Prefer stdlib; a new crate needs a reason.

## Tests

```sh
pnpm test
pnpm smoke:two-devices
cargo test --manifest-path src-tauri/Cargo.toml
cargo fmt --manifest-path src-tauri/Cargo.toml --check
```

In-file `#[cfg(test)]` modules with `tempfile::TempDir`. A test must fail when its fix is reverted — check it. The two-device smoke test is `src-tauri/tests/two_devices.rs`. On Linux, the D-Bus tests in `session_linux.rs` and `tray_linux.rs` start a private `dbus-daemon`, and skip with a message when it is not installed.

## Commits

One line, conventional: `<type>(<scope>): <summary>`. No body, no AI co-author trailers.
