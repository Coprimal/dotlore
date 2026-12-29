//! The menu-bar item (system tray on Windows and Linux): logo only, its menu, and the actions the menu
//! dispatches. While the updater holds a found update, the logo has a
//! download badge and "Check for Updates…" reads "Update to Dotlore
//! <version>…".

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use tauri::image::Image;
use tauri::include_image;
use tauri::menu::{Menu, MenuBuilder, MenuEvent, MenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{App, AppHandle, Emitter, Listener, Manager};

#[cfg(target_os = "macos")]
use crate::about;
use crate::cloud::bounded_line;
use crate::daemon::Cmd;
use crate::git;

use crate::state::{load_cfg, AppState, OpenView};
use crate::updater;
use crate::{show_window, WINDOW};

/// Longest menu-item label. A status item's menu is not a log viewer, and
/// `RootStatus::Error` is not bounded (see [`one_line`]).
const LABEL_MAX: usize = 80;

const ICON: Image<'_> = include_image!("../assets/logo_256.png");

/// `ICON` with the update badge, rendered once with AppKit: a white disc 9pt
/// across at the bottom-right of the 18pt menu-bar icon, holding SF Symbol
/// `arrow.down` (black weight) in system green blended 45 % toward black.
const ICON_UPDATE: Image<'_> = include_image!("../assets/logo_256_update.png");

/// The status dot, top-right of the 256px logo (the bottom-left already has
/// the green ball). Scaled to the menu bar it is about 7pt across.
const DOT_CX: usize = 212;
const DOT_CY: usize = 44;
const DOT_R: f32 = 40.0;
/// A transparent ring around the dot, so it reads against the blue square.
const DOT_GAP: f32 = 12.0;

const ID_OPEN: &str = "open";
const ID_SYNC: &str = "sync";
const ID_SETTINGS: &str = "settings";
const ID_UNLOCK: &str = "unlock";
const ID_STOPPED: &str = "stopped";
const ID_CONFLICTS: &str = "conflicts";
const ID_HELD: &str = "held";
const ID_LOCK: &str = "lock";
const ID_CHECK_UPDATES: &str = "check-updates";
const ID_ABOUT: &str = "about";
const ID_UPDATE: &str = "update";
const ID_QUIT: &str = "quit";

/// The update row's label is `{UPDATE_PREFIX}{version}…`.
const UPDATE_PREFIX: &str = "Update to Dotlore ";

/// The window shows the Settings dialog when it hears this, same as clicking
/// the title bar's gear icon.
pub const OPEN_SETTINGS_EVENT: &str = "dotlore://open-settings";

/// The window shows the unlock dialog when it hears this.
pub const OPEN_UNLOCK_EVENT: &str = "dotlore://open-unlock";

/// The window opens the [`OpenView`] this carries: a root's first conflict,
/// or the Errors view.
pub const OPEN_VIEW_EVENT: &str = "dotlore://open-view";

/// What the tray draws. No root names — the window lists those.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrayView {
    pub git_missing: bool,
    pub no_provider: bool,
    pub error: Option<String>,
    /// Conflicted files over every root (the `Conflicts` details summed).
    pub conflicts: usize,
    /// The first root reporting `Conflicts`: where the conflicts row opens
    /// the window. Never in a label.
    pub conflict_slug: Option<String>,
    /// Roots reporting `Error`, `RootMissing` or `GitMissing`.
    pub root_errors: usize,
    /// Incoming changes waiting for an unlock, over every root.
    pub held: usize,
    /// The version the updater found, if any.
    pub update: Option<String>,
    /// Encryption is on: the menu offers "Unlock…" or "Lock now".
    pub encryption_on: bool,
    pub unlocked: bool,
}

impl TrayView {
    fn from_app(app: &AppHandle) -> Self {
        let git_missing = git::which_git().is_none();
        let no_provider = match load_cfg(&app.state::<AppState>().home) {
            Ok(cfg) => cfg.provider_dir.is_none(),
            Err(_) => false,
        };
        let session = &app.state::<AppState>().session;
        Self {
            git_missing,
            no_provider,
            error: None,
            conflicts: 0,
            conflict_slug: None,
            root_errors: 0,
            held: 0,
            update: updater::available_version(app),
            encryption_on: session.encryption_on(),
            unlocked: session.unlocked(),
        }
    }

    fn from_status_json(payload: &str, git_missing: bool, no_provider: bool) -> Self {
        let v: serde_json::Value = serde_json::from_str(payload).unwrap_or(serde_json::Value::Null);
        let error = v.get("error").and_then(|e| e.as_str()).map(str::to_string);
        let roots: &[serde_json::Value] = v
            .get("roots")
            .and_then(|r| r.as_array())
            .map_or(&[], Vec::as_slice);
        let count = |r: &serde_json::Value, ptr: &str| {
            r.pointer(ptr)
                .and_then(|n| n.as_u64())
                .map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX))
        };
        let (mut conflicts, mut conflict_slug, mut root_errors, mut held) = (0usize, None, 0, 0);
        for r in roots {
            match r.pointer("/status/kind").and_then(|k| k.as_str()) {
                Some("Conflicts") => {
                    conflicts = conflicts.saturating_add(count(r, "/status/detail"));
                    if conflict_slug.is_none() {
                        conflict_slug = r.get("slug").and_then(|s| s.as_str()).map(str::to_string);
                    }
                }
                Some("Error" | "RootMissing" | "GitMissing") => root_errors += 1,
                _ => {}
            }
            held = usize::saturating_add(held, count(r, "/held"));
        }
        Self {
            git_missing,
            no_provider,
            error,
            conflicts,
            conflict_slug,
            root_errors,
            held,
            update: None,
            encryption_on: false,
            unlocked: false,
        }
    }

    /// The worst state worth a dot. Busy states and a missing cloud folder
    /// get none: the first would blink every poll, the second is a fresh
    /// install, not a fault.
    fn dot(&self) -> Option<Dot> {
        if self.git_missing || self.error.is_some() || self.root_errors > 0 {
            Some(Dot::Error)
        } else if self.conflicts > 0 {
            Some(Dot::Conflict)
        } else {
            None
        }
    }

    /// Held changes, while encryption is on and locked. Unlocked, a held
    /// change waits for something else (the unlock pass says why).
    fn held_waiting(&self) -> usize {
        if self.encryption_on && !self.unlocked {
            self.held
        } else {
            0
        }
    }

    /// The rows that explain the dot (and the held count), worst first:
    /// their menu id and their text, which the tooltip reuses. No root names.
    fn status_rows(&self) -> Vec<(&'static str, String)> {
        let mut rows = Vec::new();
        if self.root_errors > 0 {
            let n = self.root_errors;
            let noun = if n == 1 { "project" } else { "projects" };
            rows.push((ID_STOPPED, format!("Sync stopped in {n} {noun}")));
        }
        if self.conflicts > 0 {
            let n = self.conflicts;
            let noun = if n == 1 { "conflict" } else { "conflicts" };
            rows.push((ID_CONFLICTS, format!("{n} {noun}")));
        }
        let held = self.held_waiting();
        if held > 0 {
            let noun = if held == 1 { "change" } else { "changes" };
            rows.push((ID_HELD, format!("{held} {noun} waiting for unlock")));
        }
        rows
    }

    /// Take a status event's fields and keep the update row and the
    /// session rows, which only the updater's and the session's events set.
    /// Returns whether the view changed, so an idle tick does not rebuild
    /// the menu.
    fn apply_status(&mut self, status: TrayView) -> bool {
        let next = TrayView {
            update: self.update.clone(),
            encryption_on: self.encryption_on,
            unlocked: self.unlocked,
            ..status
        };
        let changed = *self != next;
        *self = next;
        changed
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dot {
    Conflict,
    Error,
}

impl Dot {
    /// sRGB of `--status-conflict` / `--status-error` (light theme) in
    /// `src/index.css`.
    fn rgba(self) -> [u8; 4] {
        match self {
            Dot::Conflict => [193, 127, 33, 255],
            Dot::Error => [231, 0, 11, 255],
        }
    }
}

/// The logo, badged while an update is found, with the status dot painted on
/// when there is one. The dot is top-right and the badge bottom-right.
fn icon_with(dot: Option<Dot>, update: bool) -> Image<'static> {
    let base = if update { ICON_UPDATE } else { ICON };
    let Some(dot) = dot else {
        return base;
    };
    let (w, h) = (base.width() as usize, base.height() as usize);
    let scale = w as f32 / 256.0;
    let (cx, cy) = (DOT_CX as f32 * scale, DOT_CY as f32 * scale);
    let (r, gap) = (DOT_R * scale, DOT_GAP * scale);
    let color = dot.rgba();
    let mut buf = base.rgba().to_vec();
    for y in 0..h {
        for x in 0..w {
            let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            if d >= r + gap + 0.5 {
                continue;
            }
            let px = &mut buf[(y * w + x) * 4..][..4];
            // Cut the ring, then lay the anti-aliased dot over it.
            let keep = (d - (r + gap) + 0.5).clamp(0.0, 1.0);
            px[3] = (px[3] as f32 * keep).round() as u8;
            let cover = (r - d + 0.5).clamp(0.0, 1.0);
            if cover > 0.0 {
                let a = px[3] as f32 / 255.0;
                let out = cover + a * (1.0 - cover);
                for c in 0..3 {
                    let v = (color[c] as f32 * cover + px[c] as f32 * a * (1.0 - cover)) / out;
                    px[c] = v.round() as u8;
                }
                px[3] = (out * 255.0).round() as u8;
            }
        }
    }
    Image::new_owned(buf, w as u32, h as u32)
}

/// Create the status item. The icon stays registered on the app handle.
pub fn build(app: &App) -> tauri::Result<TrayIcon> {
    // `app.trayIcon` already spawned one so the PNG is embedded; drop it so
    // this builder owns the single icon and the menu. No title — logo only.
    let _ = app.remove_tray_by_id("main");
    #[cfg(target_os = "linux")]
    crate::tray_linux::install();

    let view = TrayView::from_app(app.handle());
    let menu = build_menu(app.handle(), &view)?;
    let icon = icon_with(view.dot(), view.update.is_some());
    let tip = tooltip(&view);
    // Shared by both listeners: a status event must not drop the update row,
    // and an update event must not drop the last error. With no provider the
    // daemon never runs, so the update event cannot wait for a status tick.
    let slug: ConflictSlug = Arc::new(Mutex::new(view.conflict_slug.clone()));
    let shared = Arc::new(Mutex::new(view));
    let menu_slug = slug.clone();
    let builder = TrayIconBuilder::with_id("main");
    #[cfg(target_os = "linux")]
    let builder = match crate::tray_linux::icon_dir(&app.state::<AppState>().home) {
        Ok(dir) => builder.temp_dir_path(dir),
        Err(e) => {
            eprintln!("dotlore: tray icon folder: {e}");
            builder
        }
    };
    // Not a template: AppKit would tint it one colour and drop the dot's and
    // the badge's.
    let tray = builder
        .icon(icon)
        .icon_as_template(false)
        .tooltip(tip)
        .menu(&menu)
        .on_menu_event(move |app, event| on_menu(app, event, &menu_slug))
        .build(app)?;

    let tray_handle = tray.clone();
    let app_handle = app.handle().clone();
    let view = shared.clone();
    app.listen("dotlore://status", move |event| {
        let git_missing = git::which_git().is_none();
        let no_provider = match load_cfg(&app_handle.state::<AppState>().home) {
            Ok(cfg) => cfg.provider_dir.is_none(),
            Err(_) => false,
        };
        let mut view = view.lock().unwrap_or_else(PoisonError::into_inner);
        let next = TrayView::from_status_json(event.payload(), git_missing, no_provider);
        let before = view.dot();
        // `view` is what the menu was last built from (`build` seeds it), so
        // an unchanged status leaves the menu as it is.
        *slug.lock().unwrap_or_else(PoisonError::into_inner) = next.conflict_slug.clone();
        if view.apply_status(next) {
            refresh(&app_handle, &tray_handle, &view);
        }
        if view.dot() != before {
            set_icon(&tray_handle, &view);
        }
    });

    let tray_handle = tray.clone();
    let app_handle = app.handle().clone();
    let view = shared.clone();
    app.listen("dotlore://session", move |_| {
        apply_session(&app_handle, &tray_handle, &view);
    });
    // A session event sent before the listener existed is not repeated.
    apply_session(app.handle(), &tray, &shared);

    let tray_handle = tray.clone();
    let app_handle = app.handle().clone();
    // The version comes from the updater's state, not the payload: the
    // webview may emit events too, and must not be able to relabel this row.
    app.listen(updater::UPDATE_EVENT, move |_| {
        let mut view = shared.lock().unwrap_or_else(PoisonError::into_inner);
        let had = view.update.is_some();
        view.update = updater::available_version(&app_handle);
        refresh(&app_handle, &tray_handle, &view);
        if view.update.is_some() != had {
            set_icon(&tray_handle, &view);
        }
    });

    Ok(tray)
}

/// Take the session rows from the session's cached state, not an event
/// payload (the webview may emit events too), and rebuild the menu when
/// they changed. On its own thread: the session emits while holding its
/// event guard, and a menu rebuild off the main thread waits for the main
/// thread, which may itself be waiting on that guard ("Lock now").
fn apply_session(app: &AppHandle, tray: &TrayIcon, view: &Arc<Mutex<TrayView>>) {
    let (app, tray, view) = (app.clone(), tray.clone(), view.clone());
    std::thread::spawn(move || {
        let session = &app.state::<AppState>().session;
        let (on, unlocked) = (session.encryption_on(), session.unlocked());
        let mut view = view.lock().unwrap_or_else(PoisonError::into_inner);
        if (view.encryption_on, view.unlocked) != (on, unlocked) {
            view.encryption_on = on;
            view.unlocked = unlocked;
            refresh(&app, &tray, &view);
        }
    });
}

/// Whether the status item is up, so a found update has its badge and row
/// to show in. No side effects. On Linux the item exists even on a desktop
/// that draws none, so that is asked too.
pub fn is_shown(app: &AppHandle) -> bool {
    #[cfg(target_os = "linux")]
    if !crate::tray_linux::is_shown() {
        return false;
    }
    app.tray_by_id("main").is_some()
}

fn set_icon(tray: &TrayIcon, view: &TrayView) {
    if let Err(e) = tray.set_icon(Some(icon_with(view.dot(), view.update.is_some()))) {
        eprintln!("dotlore: tray icon: {e}");
    }
}

/// What the dot and the badge mean, e.g. "Dotlore — 2 conflicts". Stands in
/// for the badged image's accessibility description, which Tauri does not
/// expose. The engine's error goes through [`one_line`], like its menu row.
fn tooltip(view: &TrayView) -> String {
    let mut parts = Vec::new();
    if view.git_missing {
        parts.push("git not found".to_string());
    }
    if view.no_provider {
        parts.push("no cloud folder set".to_string());
    }
    if let Some(e) = &view.error {
        parts.push(format!("Error: {}", one_line(e)));
    }
    for (_, mut text) in view.status_rows() {
        // Mid-sentence: "sync stopped in …".
        if let Some(first) = text.get_mut(..1) {
            first.make_ascii_lowercase();
        }
        parts.push(text);
    }
    if view.update.is_some() {
        parts.push("update available".to_string());
    }
    if parts.is_empty() {
        "Dotlore".to_string()
    } else {
        format!("Dotlore — {}", parts.join(", "))
    }
}

/// Rebuild the menu and the tooltip from `view`.
fn refresh(app: &AppHandle, tray: &TrayIcon, view: &TrayView) {
    if let Err(e) = tray.set_tooltip(Some(tooltip(view))) {
        eprintln!("dotlore: tray tooltip: {e}");
    }
    match build_menu(app, view) {
        Ok(menu) => {
            if let Err(e) = tray.set_menu(Some(menu)) {
                eprintln!("dotlore: tray menu: {e}");
            }
        }
        Err(e) => eprintln!("dotlore: tray menu: {e}"),
    }
}

/// The conflicts row's target, copied from each status event. Its own lock,
/// never held across a menu rebuild: the menu handler runs on the main
/// thread, which a rebuild under the view's lock waits on.
type ConflictSlug = Arc<Mutex<Option<String>>>;

fn on_menu(app: &AppHandle, event: MenuEvent, slug: &ConflictSlug) {
    match event.id().as_ref() {
        ID_OPEN => show_window(app),
        ID_SYNC => {
            let _ = app.state::<AppState>().send(Cmd::SyncNow);
        }
        ID_UPDATE => updater::prompt_available(app),
        ID_CHECK_UPDATES => updater::check_now(app),
        #[cfg(target_os = "macos")]
        ID_ABOUT => about::show(app),
        #[cfg(not(target_os = "macos"))]
        ID_ABOUT => show_about(app),
        ID_SETTINGS => {
            if app.get_webview_window(WINDOW).is_none() {
                app.state::<AppState>()
                    .open_settings
                    .store(true, Ordering::SeqCst);
            }
            show_window(app);
            let _ = app.emit(OPEN_SETTINGS_EVENT, ());
        }
        ID_STOPPED => open_view(app, OpenView::Errors),
        ID_CONFLICTS => {
            let slug = slug.lock().unwrap_or_else(PoisonError::into_inner).clone();
            match slug {
                Some(slug) => open_view(app, OpenView::Conflict { slug }),
                None => show_window(app),
            }
        }
        ID_UNLOCK | ID_HELD => {
            if app.get_webview_window(WINDOW).is_none() {
                app.state::<AppState>()
                    .open_unlock
                    .store(true, Ordering::SeqCst);
            }
            show_window(app);
            let _ = app.emit(OPEN_UNLOCK_EVENT, ());
        }
        ID_LOCK => app.state::<AppState>().lock(app),
        ID_QUIT => {
            let _ = app.state::<AppState>().send(Cmd::Quit);
            app.exit(0);
        }
        _ => {}
    }
}

/// `about.rs` is AppKit's About panel. Elsewhere: a plain message with the
/// name and version, through the dialog plugin's non-blocking form.
#[cfg(not(target_os = "macos"))]
fn show_about(app: &AppHandle) {
    use tauri_plugin_dialog::DialogExt;

    let info = app.package_info();
    app.dialog()
        .message(format!("{} {}", info.name, info.version))
        .title(format!("About {}", info.name))
        .show(|_| {});
}

/// Show the window on `view`. A window built here has no listener yet, so its
/// page takes the view once on mount (same as `open_unlock`).
fn open_view(app: &AppHandle, view: OpenView) {
    if app.get_webview_window(WINDOW).is_none() {
        *app.state::<AppState>()
            .open_view
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(view.clone());
    }
    show_window(app);
    let _ = app.emit(OPEN_VIEW_EVENT, view);
}

fn build_menu(app: &AppHandle, view: &TrayView) -> tauri::Result<Menu<tauri::Wry>> {
    // Matched by the whole label: a truncated "Error: …" row may end the same.
    let actions: Vec<(&str, String)> = view
        .status_rows()
        .into_iter()
        .map(|(id, text)| (id, format!("{text}…")))
        .collect();
    let mut menu = MenuBuilder::new(app);
    let mut warns = 0usize;
    for row in menu_labels(view) {
        match row.as_deref() {
            None => menu = menu.separator(),
            Some("Open Dotlore") => menu = menu.text(ID_OPEN, "Open Dotlore"),
            Some("Sync now") => menu = menu.text(ID_SYNC, "Sync now"),
            Some("Unlock…") => menu = menu.text(ID_UNLOCK, "Unlock…"),
            Some("Lock now") => menu = menu.text(ID_LOCK, "Lock now"),
            Some("Settings…") => menu = menu.text(ID_SETTINGS, "Settings…"),
            Some("Check for Updates…") => {
                menu = menu.text(ID_CHECK_UPDATES, "Check for Updates…")
            }
            Some("About Dotlore") => menu = menu.text(ID_ABOUT, "About Dotlore"),
            Some("Quit Dotlore") => menu = menu.text(ID_QUIT, "Quit Dotlore"),
            Some(text) if text.starts_with(UPDATE_PREFIX) => menu = menu.text(ID_UPDATE, text),
            Some(text) => match actions.iter().find(|(_, label)| label == text) {
                Some((id, _)) => menu = menu.text(*id, text),
                None => {
                    warns += 1;
                    menu = menu.item(&disabled(app, format!("warn-{warns}"), text)?);
                }
            },
        }
    }
    menu.build()
}

fn disabled(
    app: &AppHandle,
    id: impl Into<tauri::menu::MenuId>,
    text: impl AsRef<str>,
) -> tauri::Result<MenuItem<tauri::Wry>> {
    MenuItem::with_id(app, id, text, false, None::<&str>)
}

#[cfg(target_os = "macos")]
const GIT_MISSING: &str = "git not found — run: xcode-select --install";
#[cfg(windows)]
const GIT_MISSING: &str = "git not found — install Git for Windows from git-scm.com, then retry";
#[cfg(target_os = "linux")]
const GIT_MISSING: &str = "git not found — install git with your package manager, then retry";

/// Menu rows: `Some(label)` or `None` for a separator. Warnings first, then
/// the enabled rows that explain the dot ("Sync stopped in N projects…", "N
/// conflicts…", "N changes waiting for unlock…"), then the actions
/// ("Unlock…" or "Lock now" among them while encryption is on), Settings,
/// the about/update-check pair, and finally Quit — and
/// never a root name. While an update is found, the update-check row reads
/// "Update to Dotlore <version>…".
pub fn menu_labels(view: &TrayView) -> Vec<Option<String>> {
    let mut items = Vec::new();
    if view.git_missing {
        items.push(Some(GIT_MISSING.to_string()));
    }
    if view.no_provider {
        items.push(Some("No cloud folder set".to_string()));
    }
    if let Some(e) = &view.error {
        items.push(Some(format!("Error: {}", one_line(e))));
    }
    for (_, text) in view.status_rows() {
        items.push(Some(format!("{text}…")));
    }
    items.push(None);
    items.push(Some("Open Dotlore".to_string()));
    items.push(Some("Sync now".to_string()));
    if view.encryption_on {
        items.push(Some(
            if view.unlocked {
                "Lock now"
            } else {
                "Unlock…"
            }
            .to_string(),
        ));
    }
    items.push(None);
    items.push(Some("Settings…".to_string()));
    items.push(None);
    items.push(Some(match &view.update {
        Some(version) => format!("{UPDATE_PREFIX}{}…", one_line(version)),
        None => "Check for Updates…".to_string(),
    }));
    items.push(Some("About Dotlore".to_string()));
    items.push(None);
    items.push(Some("Quit Dotlore".to_string()));
    items
}

/// Collapse an engine message to one bounded line.
///
/// The menu receives `RootStatus::Error` exactly as the engine
/// produced it: several hundred characters of git stderr, embedding path
/// names that came out of another device's bundle. AppKit lays a newline out
/// inside the menu item rather than interpreting it, so this is a legibility
/// guard, not an escaping one — C0/C1 controls and the bidi controls are
/// dropped, runs of whitespace collapse, and the result is truncated.
///
/// That is the whole guarantee: it is not a spoofing filter. Other invisible
/// format characters, homoglyphs and right-to-left script all survive, and a
/// bounded one-line label is the point rather than a canonical one.
pub fn one_line(s: &str) -> String {
    bounded_line(s, LABEL_MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::is_bidi_control;

    fn view() -> TrayView {
        TrayView::default()
    }

    #[test]
    fn a_peer_controlled_error_becomes_one_bounded_line() {
        let hostile = format!(
            "merge failed\n\r\x1b]0;pwn\x07\u{202e}{}",
            "/very/long/path".repeat(80)
        );
        let label = format!("Error: {}", one_line(&hostile));
        assert!(!label.contains('\n'), "{label}");
        assert!(!label.contains('\x1b'), "{label}");
        assert!(!label.contains('\x07'), "{label}");
        assert!(
            !label.chars().any(is_bidi_control),
            "a bidi override reverses the rest of the line: {label:?}"
        );
        assert!(
            label.chars().count() <= LABEL_MAX + "Error: …".len(),
            "{label}"
        );
        assert!(label.starts_with("Error: merge failed "));
    }

    /// Guard: the warning branches, and the tail that is the only way out
    /// of the app when the window will not open. No root names.
    #[test]
    fn the_menu_leads_with_every_warning_and_always_ends_with_the_way_out() {
        let s = TrayView {
            git_missing: true,
            no_provider: true,
            error: Some("cycle failed".into()),
            ..view()
        };
        assert_eq!(
            menu_labels(&s),
            vec![
                Some(GIT_MISSING.into()),
                Some("No cloud folder set".into()),
                Some("Error: cycle failed".into()),
                None,
                Some("Open Dotlore".into()),
                Some("Sync now".into()),
                None,
                Some("Settings…".into()),
                None,
                Some("Check for Updates…".into()),
                Some("About Dotlore".into()),
                None,
                Some("Quit Dotlore".into()),
            ]
        );
        #[cfg(target_os = "macos")]
        assert_eq!(GIT_MISSING, "git not found — run: xcode-select --install");
        #[cfg(windows)]
        assert_eq!(
            GIT_MISSING,
            "git not found — install Git for Windows from git-scm.com, then retry"
        );
        #[cfg(target_os = "linux")]
        assert_eq!(
            GIT_MISSING,
            "git not found — install git with your package manager, then retry"
        );
    }

    /// Guard: a healthy cycle does not list roots in the tray.
    #[test]
    fn a_healthy_menu_has_no_root_names() {
        let s = TrayView {
            no_provider: false,
            ..view()
        };
        let labels = menu_labels(&s);
        assert_eq!(
            labels,
            vec![
                None,
                Some("Open Dotlore".into()),
                Some("Sync now".into()),
                None,
                Some("Settings…".into()),
                None,
                Some("Check for Updates…".into()),
                Some("About Dotlore".into()),
                None,
                Some("Quit Dotlore".into()),
            ]
        );
        for label in labels.into_iter().flatten() {
            assert!(!label.contains(" — "), "tray must not list roots: {label}");
        }
    }

    /// Guard: "Unlock…" or "Lock now" only while encryption is on, and a
    /// status event keeps them.
    #[test]
    fn the_session_row_shows_only_with_encryption() {
        let has = |v: &TrayView, label: &str| menu_labels(v).contains(&Some(label.into()));
        let off = view();
        assert!(!has(&off, "Unlock…") && !has(&off, "Lock now"));
        let mut locked = TrayView {
            encryption_on: true,
            ..view()
        };
        assert!(has(&locked, "Unlock…") && !has(&locked, "Lock now"));
        let unlocked = TrayView {
            unlocked: true,
            ..locked.clone()
        };
        assert!(has(&unlocked, "Lock now") && !has(&unlocked, "Unlock…"));
        locked.apply_status(status(&["Synced"], None));
        assert!(has(&locked, "Unlock…"), "a status event dropped the row");
    }

    /// Guard: an available update takes the update-check row's place, and the
    /// row is the one `build_menu` wires to the updater.
    #[test]
    fn an_available_update_renames_the_check_row() {
        let plain = menu_labels(&view());
        let s = TrayView {
            update: Some("0.3.0".into()),
            ..view()
        };
        let labels = menu_labels(&s);
        let at = plain
            .iter()
            .position(|l| l.as_deref() == Some("Check for Updates…"))
            .unwrap();
        assert_eq!(labels.len(), plain.len());
        assert_eq!(labels[at], Some("Update to Dotlore 0.3.0…".into()));
        assert!(labels[at].as_deref().unwrap().starts_with(UPDATE_PREFIX));
        assert!(!labels.contains(&Some("Check for Updates…".into())));
    }

    /// Guard: the 30 s status tick must not drop the update row.
    #[test]
    fn a_status_event_keeps_the_update_row() {
        let mut shared = TrayView {
            update: Some("0.3.0".into()),
            ..view()
        };
        let tick =
            || TrayView::from_status_json(r#"{"roots":[],"error":"cycle failed"}"#, false, true);
        assert!(shared.apply_status(tick()), "a new error changes the view");
        assert_eq!(shared.update.as_deref(), Some("0.3.0"));
        assert_eq!(shared.error.as_deref(), Some("cycle failed"));
        assert!(shared.no_provider);
        // Guard: an unchanged tick must not rebuild the menu.
        assert!(!shared.apply_status(tick()), "the same tick is no change");
    }

    /// Guard: the rows that explain the dot count over every root, say
    /// singular or plural, name no root, and the held row shows only while
    /// locked.
    #[test]
    fn the_status_rows_count_conflicts_stopped_roots_and_held_changes() {
        let json = serde_json::json!({
            "roots": [
                {"slug":"alpha","status":{"kind":"Conflicts","detail":2},"held":1},
                {"slug":"beta","status":{"kind":"Conflicts","detail":1},"held":2},
                {"slug":"gamma","status":{"kind":"Error","detail":"boom"}},
            ],
            "error": null,
        })
        .to_string();
        let mut locked = TrayView {
            encryption_on: true,
            ..view()
        };
        assert!(locked.apply_status(TrayView::from_status_json(&json, false, false)));
        assert_eq!(locked.conflict_slug.as_deref(), Some("alpha"));
        let labels = menu_labels(&locked);
        assert_eq!(
            labels[..4],
            [
                Some("Sync stopped in 1 project…".into()),
                Some("3 conflicts…".into()),
                Some("3 changes waiting for unlock…".into()),
                None,
            ]
        );
        for label in labels.iter().flatten() {
            assert!(
                !["alpha", "beta", "gamma", " — "]
                    .iter()
                    .any(|s| label.contains(s)),
                "tray must not list roots: {label}"
            );
        }
        let unlocked = TrayView {
            unlocked: true,
            ..locked.clone()
        };
        assert!(!menu_labels(&unlocked)
            .iter()
            .flatten()
            .any(|l| l.contains("waiting for unlock")));

        let one = TrayView {
            conflicts: 1,
            root_errors: 2,
            held: 1,
            ..locked
        };
        let labels = menu_labels(&one);
        assert!(labels.contains(&Some("1 conflict…".into())));
        assert!(labels.contains(&Some("Sync stopped in 2 projects…".into())));
        assert!(labels.contains(&Some("1 change waiting for unlock…".into())));
    }

    /// Guard: the tooltip says what the dot means, keeps the update note,
    /// and a peer-controlled error stays one line with no bidi control.
    #[test]
    fn the_tooltip_summarizes_the_status() {
        assert_eq!(tooltip(&view()), "Dotlore");
        let two = TrayView {
            conflicts: 2,
            ..view()
        };
        assert_eq!(tooltip(&two), "Dotlore — 2 conflicts");
        let mixed = TrayView {
            conflicts: 1,
            root_errors: 1,
            held: 3,
            encryption_on: true,
            update: Some("0.3.0".into()),
            ..view()
        };
        assert_eq!(
            tooltip(&mixed),
            "Dotlore — sync stopped in 1 project, 1 conflict, \
             3 changes waiting for unlock, update available"
        );
        let hostile = TrayView {
            error: Some("merge\nfailed\u{202e}".into()),
            ..view()
        };
        assert_eq!(tooltip(&hostile), "Dotlore — Error: merge failed");
    }

    #[test]
    fn a_short_error_is_not_truncated() {
        let label = format!("Error: {}", one_line("no such provider"));
        assert_eq!(label, "Error: no such provider");
    }

    fn status(kinds: &[&str], error: Option<&str>) -> TrayView {
        let roots: Vec<_> = kinds
            .iter()
            .map(|k| serde_json::json!({ "slug": "s", "status": { "kind": k, "detail": 1 } }))
            .collect();
        let json = serde_json::json!({ "roots": roots, "error": error }).to_string();
        TrayView::from_status_json(&json, false, false)
    }

    #[test]
    fn a_healthy_or_busy_status_has_no_dot() {
        let v = status(&["Synced", "Checking", "Pending", "Retrying"], None);
        assert_eq!(v.dot(), None);
    }

    #[test]
    fn a_conflict_shows_the_conflict_dot() {
        assert_eq!(
            status(&["Synced", "Conflicts"], None).dot(),
            Some(Dot::Conflict)
        );
    }

    #[test]
    fn an_error_outranks_a_conflict() {
        assert_eq!(
            status(&["Conflicts", "Error"], None).dot(),
            Some(Dot::Error)
        );
        assert_eq!(status(&["RootMissing"], None).dot(), Some(Dot::Error));
        assert_eq!(
            status(&["Conflicts"], Some("cycle failed")).dot(),
            Some(Dot::Error)
        );
        let git = TrayView {
            git_missing: true,
            ..view()
        };
        assert_eq!(git.dot(), Some(Dot::Error));
    }

    /// Guard: a fresh install with no cloud folder is not an error.
    #[test]
    fn no_cloud_folder_has_no_dot() {
        let v = TrayView {
            no_provider: true,
            ..view()
        };
        assert_eq!(v.dot(), None);
    }

    #[test]
    fn the_dot_is_painted_top_right_and_leaves_the_logo_ball_alone() {
        let plain = icon_with(None, false);
        let dotted = icon_with(Some(Dot::Error), false);
        let (w, h) = (dotted.width() as usize, dotted.height() as usize);
        let px = |img: &Image<'_>, x: usize, y: usize| {
            let i = (y * w + x) * 4;
            img.rgba()[i..i + 4].to_vec()
        };
        let (cx, cy) = (w * DOT_CX / 256, h * DOT_CY / 256);
        assert_eq!(px(&dotted, cx, cy), Dot::Error.rgba().to_vec());
        assert_eq!(px(&plain, cx, cy), px(&ICON, cx, cy));
        // The green ball, bottom-left.
        let (bx, by) = (w * 50 / 256, h * 200 / 256);
        assert_eq!(px(&dotted, bx, by), px(&ICON, bx, by));
    }

    #[test]
    fn a_status_event_never_copies_slugs() {
        let json = r#"{
            "roots": [
                {"slug":"alpha","path":"/a","name":"a","is_agent":false,"status":{"kind":"Conflicts","detail":2}},
                {"slug":"beta","path":"/b","name":"b","is_agent":false,"status":{"kind":"Synced"}}
            ],
            "error": null
        }"#;
        let view = TrayView::from_status_json(json, false, false);
        let labels = menu_labels(&view);
        for label in labels.into_iter().flatten() {
            assert!(
                !label.contains("alpha") && !label.contains("beta"),
                "tray must not list roots: {label}"
            );
        }
    }
}
