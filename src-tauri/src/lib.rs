//! Core engine for dotlore: staging git repos and per-device cloud bundles.

pub mod cloud;
pub mod config;
pub mod conflict;
pub mod crypt;
pub mod daemon;
pub mod engine;
pub mod git;
pub mod mirror;
pub mod portable;
pub mod project;
pub mod repo;
pub mod settings;
pub mod trash;

#[cfg(target_os = "macos")]
mod about;
#[cfg(target_os = "macos")]
mod alert;
mod commands;
#[cfg(target_os = "linux")]
mod instance_linux;
#[cfg(target_os = "macos")]
mod login_item;
#[cfg(target_os = "linux")]
mod login_linux;
#[cfg(windows)]
mod login_win;
mod nofollow;
#[cfg(target_os = "linux")]
mod session_linux;
#[cfg(target_os = "macos")]
mod session_mac;
#[cfg(windows)]
mod session_win;
mod state;
mod tray;
#[cfg(target_os = "linux")]
mod tray_linux;
mod updater;
#[cfg(target_os = "macos")]
mod upload_mac;
#[cfg(target_os = "linux")]
mod webview_linux;

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};

use anyhow::Result;
use tauri::{AppHandle, Manager, RunEvent, WebviewWindow, WebviewWindowBuilder, WindowEvent};

use config::Config;
#[cfg(target_os = "linux")]
pub use login_linux::set_environment;

use state::AppState;

const WINDOW: &str = "main";

pub fn run(home: PathBuf, home_dir: PathBuf) {
    if let Err(e) = load(&home) {
        eprintln!("dotlore: {e:#}");
        std::process::exit(1);
    }
    // Held, not dropped: the binding keeps the file — and the lock — alive for
    // as long as the process, and `App::run` never returns.
    #[cfg(not(windows))]
    let _instance = single_instance(&home);
    // Only the copy that holds the lock may take over the socket.
    #[cfg(target_os = "linux")]
    let socket_home = _instance.is_some().then(|| home.clone());

    let context = tauri::generate_context!();
    // Tauri would first build this icon itself, with its file in a folder
    // every user of the machine shares, and not start when that one belongs
    // to somebody else. `tray::build` makes its own.
    #[cfg(target_os = "linux")]
    let context = {
        let mut context = context;
        context.config_mut().app.tray_icon = None;
        context
    };

    let builder = tauri::Builder::default();
    // First, so a second copy hands over to this one's window and exits
    // before anything else starts; the `app.lock` check follows in `setup`.
    #[cfg(windows)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _, _| {
        // Posted, not run here: the callback runs inside the other copy's
        // `SendMessageW`, and `show_window` may build a whole webview. From
        // another thread, since `run_on_main_thread` runs a task inline
        // when it is already on the main thread.
        let handle = app.clone();
        std::thread::spawn(move || {
            let task = handle.clone();
            let _ = handle.run_on_main_thread(move || second_launch(&task));
        });
    }));
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(move |app| {
            #[cfg(windows)]
            if let Some(file) = single_instance(&home) {
                let _ = INSTANCE_LOCK.set(file);
            }

            // Regular (the Tauri default) shows the Dock icon while the window
            // is open; closing it drops to Accessory, leaving only the
            // menu-bar item, and `show_window` brings the icon back.
            #[cfg(target_os = "macos")]
            let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);

            if let Some(window) = app.get_webview_window(WINDOW) {
                watch_window(app.handle(), &window);
            }

            #[cfg(target_os = "macos")]
            if let Err(e) = login_item::upgrade(&home_dir) {
                eprintln!("dotlore: {e:#}");
            }
            #[cfg(windows)]
            if let Err(e) = login_win::upgrade(&home_dir) {
                eprintln!("dotlore: {e:#}");
            }
            #[cfg(target_os = "linux")]
            if let Err(e) = login_linux::upgrade(&home_dir) {
                eprintln!("dotlore: {e:#}");
            }
            app.manage(AppState::new(home, home_dir));
            app.state::<AppState>().start_runtime(app.handle());
            #[cfg(target_os = "macos")]
            session_mac::install(app);
            #[cfg(windows)]
            session_win::install(app);
            #[cfg(target_os = "linux")]
            session_linux::install(app);
            #[cfg(target_os = "macos")]
            about::install(app)?;
            // The tray listens for `dotlore://update` before the first check runs.
            tray::build(app)?;
            updater::install(app)?;
            show_window(app.handle());
            // Last, now that there is an app to show. A copy started before
            // this only prints that one is already running.
            #[cfg(target_os = "linux")]
            if let Some(home) = socket_home {
                let handle = app.handle().clone();
                instance_linux::listen(&home, move || {
                    let task = handle.clone();
                    let _ = handle.run_on_main_thread(move || second_launch(&task));
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_roots,
            commands::tracked_files,
            commands::tracked_stats,
            commands::read_file,
            commands::conflicts,
            commands::open_resolution,
            commands::close_resolution,
            commands::resolve_conflict,
            commands::resolve_binary,
            commands::provider_dir,
            commands::open_cloud_folder,
            commands::cloud_upload,
            commands::app_home,
            commands::open_app_home,
            commands::open_trash,
            commands::list_trash,
            commands::read_trash_file,
            commands::restore_trash,
            commands::delete_trash,
            commands::empty_trash,
            commands::delete_trash_older_than,
            commands::file_history,
            commands::deleted_files,
            commands::read_history_file,
            commands::restore_history,
            commands::git_missing,
            commands::sync_now,
            commands::set_provider,
            commands::add_root,
            commands::import_installed_agents,
            commands::link_root,
            commands::relocate_root,
            commands::remove_root,
            commands::forget_root,
            commands::wipe_cloud_data,
            commands::encryption_status,
            commands::unlock,
            commands::approve_rekey,
            commands::confirm_downgrade,
            commands::lock,
            commands::change_password,
            commands::dismiss_encryption_notice,
            commands::set_lock_policy,
            commands::set_encryption_choice,
            commands::onboarding_state,
            commands::finish_onboarding,
            commands::recover_root,
            commands::list_linkable,
            commands::list_entries,
            commands::list_entry_children,
            commands::inspect_entry,
            commands::track_entry,
            commands::untrack_entry,
            commands::default_patterns,
            commands::set_default_patterns,
            commands::sensitive_patterns,
            commands::builtin_sensitive_patterns,
            commands::sensitive_match,
            commands::set_sensitive_patterns,
            commands::pattern_catalogs,
            commands::set_pattern_catalog,
            commands::default_ignore,
            commands::set_default_ignore,
            commands::apply_default_ignore,
            commands::project_ignore,
            commands::set_project_ignore,
            commands::apply_default_patterns,
            commands::device_name,
            commands::set_device_name,
            commands::list_devices,
            commands::max_file_mb,
            commands::set_max_file_mb,
            commands::max_seed_folder_mb,
            commands::set_max_seed_folder_mb,
            commands::trash_max_mb,
            commands::set_trash_max_mb,
            commands::set_root_name,
            commands::list_cloud_mounts,
            commands::icloud_dir,
            commands::login_item_enabled,
            commands::set_login_item,
            commands::update_available,
            commands::prompt_update,
            commands::take_open_settings,
            commands::take_open_unlock,
            commands::take_open_view,
        ])
        .build(context)
        .expect("error while running Dotlore")
        .run(|app, event| {
            // Only the macOS arm below needs the handle.
            #[cfg(not(target_os = "macos"))]
            let _ = app;
            match event {
                #[cfg(target_os = "macos")]
                RunEvent::Reopen { .. } => show_window(app),
                // Closing the window destroys it, webview and all, so a hidden
                // window does not keep WebKit's content process alive. The app
                // itself lives on in the menu bar; only Quit (`exit(0)`) ends it.
                RunEvent::ExitRequested {
                    code: None, api, ..
                } => api.prevent_exit(),
                #[cfg(target_os = "linux")]
                RunEvent::Exit => instance_linux::remove(),
                _ => {}
            }
        });
}

/// Show the window, building it again from the config if it was closed.
pub(crate) fn show_window(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
    let window = match app.get_webview_window(WINDOW) {
        Some(window) => window,
        None => match build_window(app) {
            Ok(window) => window,
            Err(e) => {
                eprintln!("dotlore: window: {e}");
                return;
            }
        },
    };
    let _ = window.show();
    let _ = window.set_focus();
}

/// Another launch of the app: bring the running copy's window back, out of
/// the taskbar if it was minimized.
#[cfg(any(windows, target_os = "linux"))]
fn second_launch(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(WINDOW) {
        let _ = window.unminimize();
    }
    show_window(app);
}

fn build_window(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == WINDOW)
        .ok_or(tauri::Error::WindowNotFound)?;
    let window = WebviewWindowBuilder::from_config(app, config)?.build()?;
    watch_window(app, &window);
    Ok(window)
}

fn watch_window(app: &AppHandle, window: &WebviewWindow) {
    if let Some(icon) = app.default_window_icon() {
        let _ = window.set_icon(icon.clone());
    }
    #[cfg(target_os = "linux")]
    webview_linux::watch(app, window);
    let handle = app.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::Destroyed = event {
            // A resolver open in the old page never got to close its snapshot.
            handle.state::<AppState>().close_all_snapshots();
            #[cfg(target_os = "macos")]
            let _ = handle.set_activation_policy(tauri::ActivationPolicy::Accessory);
        }
    });
}

/// Fresh config under the home lock.
///
/// The lock is dropped before anything builds an engine: every engine entry
/// point takes it again and `std::fs::File::lock` is not reentrant.
fn load(home: &Path) -> Result<Config> {
    let _guard = config::lock(home)?;
    Config::load(home)
}

/// The `app.lock` file [`single_instance`] holds on Windows, kept — and the
/// lock with it — for the life of the process.
#[cfg(windows)]
static INSTANCE_LOCK: std::sync::OnceLock<File> = std::sync::OnceLock::new();

/// One menu-bar app per home — or this copy leaves quietly.
///
/// Ticking "Start at login" bootstraps a `RunAtLoad` LaunchAgent, and launchd
/// starts the program the instant it is bootstrapped. Without this the user
/// would get a second status item and a second daemon on the same home just
/// for ticking a box. (The home lock serialises them, so nothing was ever
/// corrupted — it was just plainly broken.) The agent sets `KeepAlive false`,
/// so the copy that exits here is not respawned.
///
/// Deliberately **not** [`config::lock`]: that is the engine's home lock,
/// taken and released around every single operation. Holding it for the life
/// of the process would deadlock the daemon's first cycle.
///
/// A lock file that cannot be opened or flocked is not a reason to refuse to
/// run — only a lock another process is holding is.
fn single_instance(home: &Path) -> Option<File> {
    let path = home.join("app.lock");
    let opened = File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path);
    let file = match opened {
        Ok(file) => file,
        Err(e) => {
            eprintln!("dotlore: {}: {e}", path.display());
            return None;
        }
    };
    match file.try_lock() {
        Ok(()) => Some(file),
        Err(TryLockError::WouldBlock) => {
            #[cfg(target_os = "linux")]
            if instance_linux::hand_over(home) {
                eprintln!("dotlore: already running — showing its window");
                std::process::exit(0);
            }
            #[cfg(target_os = "macos")]
            const ALREADY_RUNNING: &str = "dotlore: already running — use the menu bar item";
            #[cfg(not(target_os = "macos"))]
            const ALREADY_RUNNING: &str = "dotlore: already running — use the system tray item";
            eprintln!("{ALREADY_RUNNING}");
            std::process::exit(0);
        }
        Err(TryLockError::Error(e)) => {
            eprintln!("dotlore: {}: {e}", path.display());
            None
        }
    }
}
